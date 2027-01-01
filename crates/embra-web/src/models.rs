//! A native model's files (experimental) through the web console, behind the
//! console's token like every route: the way in on a machine that cannot
//! reach the catalogue's source.
//!
//! A model has two files: the model itself, and what it reads images
//! through (its image file). `PUT /api/models/{id}` takes one of them as the
//! body, and which of the two it is the upload's size says: the catalogue's
//! sizes are all different (`embra-boot`'s
//! `no_two_files_of_the_catalogue_have_one_size`). The body is handed to the
//! updater's `model-import`, which checks it against the catalogue (its
//! size, then the sha256 compiled into the image) while it writes it, and
//! keeps nothing of a file that is not the catalogue's. `GET
//! /api/models/{id}/upload-check` says beforehand what such a `PUT` would be
//! told. `GET /api/models` lists the catalogue with each file's name and
//! size, so that a page can tell which model's which file a picked file is.
//!
//! A model that comes with a policy on its use is taken after the operator
//! accepted that policy on the machine: the brain records it (`/native
//! accept <model>`), and both routes refuse before the first byte until
//! then, as the updater does. `GET /api/models` says each model's licence
//! with that policy and how its terms stand.
//!
//! The file is several gigabytes: it is streamed to the updater as it
//! arrives and never held. The routes read DATA and the acceptances
//! themselves and reach no service; the brain is not asked, and loads
//! nothing (`/native use` does).

use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use axum::Json;
use axum::body::Body;
use axum::extract::{Path as UrlPath, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use embra_boot::native_model::{self as native, Installed, NativeModel, Part};
use futures_util::StreamExt;
use serde_json::json;
use tokio::io::AsyncWriteExt;

use crate::backups::{RESERVE_BYTES, Refusal, UploadCheck, free_bytes, reason, refuse};
use crate::media::json_error;
use crate::state::AppState;

/// Where the OS keeps the models' files.
pub const MODELS_ROOT: &str = native::MODELS_DIR;
/// Where the OS keeps the operator's acceptances of the models' terms.
pub const MODEL_TERMS: &str = native::TERMS_DIR;
/// How long the updater has to finish once the upload's last byte was handed
/// to it: the file's sync, its rename, its record. It hashed as it wrote.
const FINISH_TIMEOUT: Duration = Duration::from_secs(600);

const BUSY: &str = "another model file is being uploaded; wait for it to end or cancel it";

fn catalogue_ids() -> String {
    native::CATALOGUE.iter().map(|m| m.id).collect::<Vec<_>>().join(", ")
}

/// How one of a model's files stands, in the updater's words for its list.
fn stands(model: &NativeModel, part: Part, models: &Path) -> &'static str {
    match native::installed_part(model, part, models) {
        Installed::Verified => "installed",
        Installed::No => "not installed",
        // A job may be writing it at this moment.
        Installed::Partial(_) => "incomplete",
        Installed::Unverified(_) => "installed, not usable",
    }
}

/// How a model's terms stand on this machine, for the list: `none` when it
/// comes with its licence alone.
fn terms_word(model: &NativeModel, terms: &Path) -> &'static str {
    match native::terms_of(model, terms) {
        native::Terms::None => "none",
        native::Terms::Accepted(_) => "accepted",
        native::Terms::Open(_) => "not accepted",
    }
}

/// `GET /api/models`: the catalogue, with what a page needs to tell which
/// model's which file a file is (each file's name and its size) and how each
/// stands. A model's own keys are its model file's; `images` is its image
/// file. `licence` is the model's licence with the policy on its use, when
/// it comes with one, and `terms` how that policy stands here.
pub async fn api_models_list(State(st): State<AppState>) -> Response {
    let models: Vec<_> = native::CATALOGUE
        .iter()
        .map(|m| {
            json!({
                "id": m.id, "label": m.label, "file": m.file, "bytes": m.bytes, "url": m.url(), "state": stands(m, Part::Model, &st.models_root),
                "licence": m.licence_words(), "terms": terms_word(m, &st.model_terms),
                "images": { "file": m.images.file, "bytes": m.images.bytes, "url": m.url_of(Part::Images), "state": stands(m, Part::Images, &st.models_root) },
            })
        })
        .collect();
    (StatusCode::OK, Json(json!({ "experimental": true, "models": models }))).into_response()
}

/// The other of a model's two files.
fn other(part: Part) -> Part {
    match part {
        Part::Model => Part::Images,
        Part::Images => Part::Model,
    }
}

/// Why an upload of `bytes` for the model `id` is refused before it starts,
/// if it is; else the model and which of its two files the upload is, as
/// its size says. `terms` is where the operator's acceptances are kept,
/// `free` is what DATA has, and `job_runs` whether a model job holds the
/// lock now (an install, an upload, a removal). The updater's
/// `model-import` holds the same rules; what it finds in the file comes
/// after the last byte.
pub fn upload_refusal(models: &Path, terms: &Path, id: &str, bytes: Option<u64>, free: u64, job_runs: bool) -> Result<(&'static NativeModel, Part), Refusal> {
    let refuse = |status, error: String| Err(Refusal { status, error });
    let Some(model) = native::by_id(id) else {
        let shown: String = id.chars().take(60).collect();
        return refuse(StatusCode::NOT_FOUND, format!("{shown:?} is not a native model of this release (experimental): {}", catalogue_ids()));
    };
    // A model that comes with a policy on its use: nothing of it is taken
    // before the operator accepted that policy on this machine.
    if !native::terms_settled(model, terms) {
        let open = native::terms_open_words(model).unwrap_or_else(|| format!("the terms of {} are not accepted on this machine", model.id));
        return refuse(StatusCode::FORBIDDEN, format!("{open}; nothing was uploaded"));
    }
    let there = |part: Part| native::installed_part(model, part, models) == Installed::Verified;
    if Part::ALL.into_iter().all(there) {
        return refuse(
            StatusCode::CONFLICT,
            format!("{} is installed and checked already, both of its files; /native remove {} first, to put them in again", model.id, model.id),
        );
    }
    if job_runs {
        return refuse(
            StatusCode::CONFLICT,
            "a model job runs (an install, an upload or a removal); /native shows it, and it has to end first".to_string(),
        );
    }
    let Some(bytes) = bytes else {
        return refuse(
            StatusCode::LENGTH_REQUIRED,
            "the upload has to say its size (a Content-Length header; a browser and curl -T <file> send one)".to_string(),
        );
    };
    let Some(part) = model.part_of_size(bytes) else {
        return refuse(
            StatusCode::BAD_REQUEST,
            format!(
                "this file is {bytes} bytes, and the catalogue's files of {} are {} ({}, {} bytes) and its image file {} ({} bytes)",
                model.id, model.file, model.quantisation, model.bytes, model.images.file, model.images.bytes
            ),
        );
    };
    if there(part) {
        let missing = model.part(other(part));
        return refuse(
            StatusCode::CONFLICT,
            format!(
                "the {} of {} is installed and checked already; its {} ({}, {} bytes) is the one that is not",
                part.words(),
                model.id,
                other(part).words(),
                missing.file,
                missing.bytes
            ),
        );
    }
    if bytes.checked_add(RESERVE_BYTES).is_none_or(|needed| free < needed) {
        return refuse(
            StatusCode::INSUFFICIENT_STORAGE,
            format!(
                "DATA has {} MB free; the file is {} MB and leaves a reserve of {} MB. Free some (/backup delete <name>, /native remove <model>) and upload again",
                free / (1024 * 1024),
                bytes.div_ceil(1024 * 1024),
                RESERVE_BYTES / (1024 * 1024)
            ),
        );
    }
    Ok((model, part))
}

/// The refusal known before the first byte, with the room DATA was read to
/// have: the handlers read it, a test names it.
fn precheck(st: &AppState, id: &str, bytes: Option<u64>, free: std::io::Result<u64>) -> Result<(&'static NativeModel, Part), Refusal> {
    let models = &st.models_root;
    match free {
        Ok(free) => upload_refusal(models, &st.model_terms, id, bytes, free, native::job_running(models)),
        Err(e) => Err(Refusal { status: StatusCode::INTERNAL_SERVER_ERROR, error: format!("the room on DATA could not be read: {e}") }),
    }
}

/// `GET /api/models/{id}/upload-check?bytes=N`: what a `PUT` of that size
/// for that model would be told before its first byte. A browser asks this
/// first: over HTTP/1.1 an answer sent while the body is still on its way
/// may never reach the page.
pub async fn api_model_upload_check(State(st): State<AppState>, UrlPath(id): UrlPath<String>, Query(q): Query<UploadCheck>) -> Response {
    let free = free_bytes(&st.models_root);
    check_model(&st, &id, q.bytes, free)
}

fn check_model(st: &AppState, id: &str, bytes: Option<u64>, free: std::io::Result<u64>) -> Response {
    if st.model_upload.try_lock().is_err() {
        return json_error(StatusCode::CONFLICT, BUSY.to_string());
    }
    match precheck(st, id, bytes, free) {
        Ok((model, part)) => (StatusCode::OK, Json(json!({ "ok": true, "model": model.id, "part": part.words(), "file": model.part(part).file }))).into_response(),
        Err(r) => json_error(r.status, r.error),
    }
}

/// The updater's `model-import <id>`, with `images` after the id for the
/// model's image file, and the file on its standard input. The child never
/// carries the console's token (`access::TOKEN_ENV`).
pub(crate) fn import_command(updater: &Path, model: &NativeModel, part: Part) -> tokio::process::Command {
    let mut cmd = tokio::process::Command::new(updater);
    cmd.arg("model-import").arg(model.id);
    if part == Part::Images {
        cmd.arg("images");
    }
    cmd.env_remove(crate::access::TOKEN_ENV)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    cmd
}

/// What an upload came to.
#[derive(Debug, PartialEq, Eq)]
enum Received {
    /// Checked against the catalogue and installed; the bytes taken.
    Installed(u64),
    /// The updater refused the file; its reason. Nothing of it is kept.
    Refused(String),
    /// The updater failed, or could not be run.
    Failed(String),
    /// The client went away before the upload's end.
    Interrupted(String),
}

/// Hand the body to the updater as it arrives. The whole body is read
/// whatever the updater says on the way: when it ends early the rest is
/// dropped, and the answer goes out after the last byte, where a browser
/// that is still sending can read it.
async fn receive(updater: &Path, models: &Path, model: &'static NativeModel, part: Part, headers: &HeaderMap, body: Body) -> Received {
    let mut child = match import_command(updater, model, part).spawn() {
        Ok(c) => c,
        Err(e) => {
            crate::backups::take_what_is_sent(headers, body).await;
            return Received::Failed(format!("{} could not be run: {e}", updater.display()));
        }
    };
    let mut pipe = child.stdin.take();
    let mut frames = body.into_data_stream();
    let mut taken: u64 = 0;
    while let Some(frame) = frames.next().await {
        let chunk = match frame {
            Ok(chunk) => chunk,
            Err(e) => {
                // The updater is ended in the middle of its writing: what it
                // had written is no download to go on from, and goes.
                drop(pipe);
                let _ = child.start_kill();
                let _ = child.wait().await;
                let _ = tokio::fs::remove_file(model.partial_of(part, models)).await;
                return Received::Interrupted(e.to_string());
            }
        };
        taken += chunk.len() as u64;
        if let Some(to_updater) = pipe.as_mut()
            && to_updater.write_all(&chunk).await.is_err()
        {
            pipe = None;
        }
    }
    drop(pipe);
    let out = match tokio::time::timeout(FINISH_TIMEOUT, child.wait_with_output()).await {
        Ok(Ok(out)) => out,
        Ok(Err(e)) => return Received::Failed(format!("the updater could not be waited for: {e}")),
        Err(_) => return Received::Failed(format!("the updater did not finish within {} s of the upload's end", FINISH_TIMEOUT.as_secs())),
    };
    match out.status.code() {
        // 3: the model was installed and checked meanwhile, and nothing was to do.
        Some(0) | Some(3) => Received::Installed(taken),
        Some(2) => Received::Refused(reason(&out.stderr).trim_start_matches("refused: ").to_string()),
        Some(n) => Received::Failed(format!("the updater ended with code {n}: {}", reason(&out.stderr))),
        None => Received::Failed("the updater was ended by a signal".to_string()),
    }
}

/// `PUT /api/models/{id}`: one of the model's two files as the body, its
/// size saying which. One upload at a time. 201 when the updater checked it
/// against the catalogue and installed it; 422 with its reason when the file
/// is not the catalogue's or was cut short, and nothing of it is kept.
pub async fn api_model_put(State(st): State<AppState>, UrlPath(id): UrlPath<String>, headers: HeaderMap, body: Body) -> Response {
    let free = free_bytes(&st.models_root);
    put_model(&st, &id, &headers, body, free).await
}

async fn put_model(st: &AppState, id: &str, headers: &HeaderMap, body: Body, free: std::io::Result<u64>) -> Response {
    let bytes = headers.get(header::CONTENT_LENGTH).and_then(|v| v.to_str().ok()).and_then(|v| v.parse::<u64>().ok());
    let Ok(one_at_a_time) = st.model_upload.clone().try_lock_owned() else {
        return refuse(headers, body, StatusCode::CONFLICT, BUSY.to_string()).await;
    };
    let (model, part) = match precheck(st, id, bytes, free) {
        Ok(found) => found,
        Err(r) => {
            // The door is not held while a refused body is read and dropped.
            drop(one_at_a_time);
            return refuse(headers, body, r.status, r.error).await;
        }
    };
    let file = model.part(part);
    tracing::info!(model = model.id, part = part.words(), bytes = file.bytes, "model upload: receiving");
    match receive(&st.updater, &st.models_root, model, part, headers, body).await {
        Received::Installed(taken) => {
            tracing::info!(model = model.id, part = part.words(), bytes = taken, "model upload: checked and installed");
            (StatusCode::CREATED, Json(json!({ "model": model.id, "part": part.words(), "file": file.file, "bytes": taken }))).into_response()
        }
        Received::Refused(why) => {
            tracing::info!(model = model.id, part = part.words(), "model upload: refused: {why}");
            json_error(StatusCode::UNPROCESSABLE_ENTITY, why)
        }
        Received::Failed(why) => {
            tracing::warn!(model = model.id, part = part.words(), "model upload: failed: {why}");
            json_error(StatusCode::INTERNAL_SERVER_ERROR, why)
        }
        Received::Interrupted(why) => {
            tracing::info!(model = model.id, part = part.words(), "model upload: interrupted, nothing kept: {why}");
            json_error(StatusCode::BAD_REQUEST, "the upload was interrupted; nothing was kept".to_string())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;
    use serde_json::Value;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;
    use std::sync::Arc;

    const FIRST: &str = "qwen3.8-27b";

    fn first() -> &'static NativeModel {
        native::by_id(FIRST).unwrap()
    }

    /// A models directory of this test's own, and a stand-in for the
    /// updater: a shell script that is given `model-import <id>` and the
    /// file on its standard input, as the updater is.
    fn scratch(tag: &str, updater: &str) -> (PathBuf, PathBuf) {
        let dir = std::env::temp_dir().join(format!("embra-web-model-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let root = dir.join("models");
        std::fs::create_dir_all(&root).unwrap();
        let script = dir.join("updater.sh");
        std::fs::write(&script, format!("#!/bin/sh\n[ \"$1\" = ready ] && exit 0\n{}", updater.replace("ROOT", &root.to_string_lossy()))).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        // A test beside this one may fork while the script was open for
        // writing here (ETXTBSY): it is run once here, until it can be
        // (`backups::tests::scratch`).
        for _ in 0..400 {
            match std::process::Command::new(&script).arg("ready").status() {
                Err(e) if e.raw_os_error() == Some(libc::ETXTBSY) => std::thread::sleep(Duration::from_millis(5)),
                other => {
                    assert!(other.unwrap().success(), "the stand-in updater runs");
                    break;
                }
            }
        }
        (root, script)
    }

    fn state(root: &Path, updater: &Path) -> AppState {
        let (mut st, _input) = AppState::stub();
        st.models_root = Arc::from(root);
        st.model_terms = Arc::from(terms(root).as_path());
        st.updater = Arc::from(updater);
        st
    }

    /// Where a test's machine keeps the acceptances of the models' terms:
    /// beside its models, and empty until a test accepts.
    fn terms(root: &Path) -> PathBuf {
        root.with_extension("terms")
    }

    /// The headers of an upload that says the catalogue's size for the 27B.
    fn sized(len: u64) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert(header::CONTENT_LENGTH, HeaderValue::from_str(&len.to_string()).unwrap());
        h
    }

    async fn answer(resp: Response) -> (StatusCode, Value) {
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20).await.unwrap();
        (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
    }

    /// Put one of the model's files there as the updater leaves it: of the
    /// catalogue's size (sparse) with the record that vouches for it.
    fn install(model: &NativeModel, part: Part, models: &Path) {
        std::fs::create_dir_all(model.dir(models)).unwrap();
        std::fs::File::create(model.path_of(part, models)).unwrap().set_len(model.part(part).bytes).unwrap();
        let meta = std::fs::metadata(model.path_of(part, models)).unwrap();
        native::write_verified(&model.verified_of(part, models), &native::Verified::of_part(model, part, &meta)).unwrap();
    }

    #[test]
    fn an_upload_is_refused_before_its_first_byte_on_its_model_its_size_and_the_room() {
        let (root, _) = scratch("refusal", "");
        let model = first();
        let room = model.bytes + RESERVE_BYTES;
        let taken = |bytes: u64, free: u64| upload_refusal(&root, &terms(&root), FIRST, Some(bytes), free, false).map(|(m, part)| (m.id, part));
        assert_eq!(taken(model.bytes, room), Ok((FIRST, Part::Model)), "the file and the reserve fit exactly");
        // The size says which of the model's two files an upload is.
        assert_eq!(taken(model.images.bytes, model.images.bytes + RESERVE_BYTES), Ok((FIRST, Part::Images)));

        let refused = |id: &str, bytes: Option<u64>, free: u64, job: bool| upload_refusal(&root, &terms(&root), id, bytes, free, job).unwrap_err();
        let r = refused("qwen3.8-9b", Some(1), u64::MAX, false);
        assert_eq!(r.status, StatusCode::NOT_FOUND);
        assert_eq!(r.error, "\"qwen3.8-9b\" is not a native model of this release (experimental): qwen3.8-27b, qwen3.8-27b-bf16, inkling-2-mini, qwen4-35b-a3b, bonsai-2.5-27b, muse-glimmer-1.5-30b, muse-glimmer-1.5-30b-bf16");
        for traversal in ["../etc", "a/b", "", ".hidden"] {
            assert_eq!(refused(traversal, Some(1), u64::MAX, false).status, StatusCode::NOT_FOUND, "{traversal:?}: an id is a catalogue's or nothing");
        }
        assert_eq!(refused(FIRST, None, u64::MAX, false).status, StatusCode::LENGTH_REQUIRED);
        let r = refused(FIRST, Some(1234), u64::MAX, false);
        assert_eq!(r.status, StatusCode::BAD_REQUEST);
        assert_eq!(
            r.error,
            "this file is 1234 bytes, and the catalogue's files of qwen3.8-27b are Qwen3.8-27B-Q4_K_M.gguf (Q4_K_M, 17005351136 bytes) and its image file mmproj-Qwen3.8-27B-F16.gguf (927607008 bytes)"
        );
        // The other model's image file is not this model's: the id and the size have to agree.
        let other = native::by_id("qwen4-35b-a3b").unwrap();
        assert_eq!(refused(FIRST, Some(other.images.bytes), u64::MAX, false).status, StatusCode::BAD_REQUEST);
        let r = refused(FIRST, Some(model.images.bytes), model.images.bytes + RESERVE_BYTES - 1, false);
        assert_eq!(r.status, StatusCode::INSUFFICIENT_STORAGE);
        assert!(r.error.starts_with("DATA has 1140 MB free; the file is 885 MB and leaves a reserve of 256 MB."), "{}", r.error);
        let r = refused(FIRST, Some(model.bytes), room - 1, false);
        assert_eq!(r.status, StatusCode::INSUFFICIENT_STORAGE);
        assert!(r.error.starts_with("DATA has 16473 MB free; the file is 16218 MB and leaves a reserve of 256 MB."), "{}", r.error);
        let r = refused(FIRST, Some(model.bytes), u64::MAX, true);
        assert_eq!(r.status, StatusCode::CONFLICT);
        assert!(r.error.starts_with("a model job runs (an install, an upload or a removal)"), "{}", r.error);

        // A file that is installed and checked is not taken a second time,
        // and the refusal names the one that is still missing; that one is
        // taken.
        install(model, Part::Model, &root);
        let r = refused(FIRST, Some(model.bytes), u64::MAX, false);
        assert_eq!(r.status, StatusCode::CONFLICT);
        assert_eq!(
            r.error,
            "the model file of qwen3.8-27b is installed and checked already; its image file (mmproj-Qwen3.8-27B-F16.gguf, 927607008 bytes) is the one that is not"
        );
        assert_eq!(taken(model.images.bytes, u64::MAX), Ok((FIRST, Part::Images)));
        // With both there the model takes no file, whatever its size.
        install(model, Part::Images, &root);
        for bytes in [Some(model.bytes), Some(model.images.bytes), Some(1234), None] {
            let r = refused(FIRST, bytes, u64::MAX, false);
            assert_eq!(r.status, StatusCode::CONFLICT, "{bytes:?}");
            assert_eq!(r.error, "qwen3.8-27b is installed and checked already, both of its files; /native remove qwen3.8-27b first, to put them in again");
        }
        // The other model is not touched by it.
        assert_eq!(upload_refusal(&root, &terms(&root), "qwen4-35b-a3b", Some(other.bytes), u64::MAX, false).map(|(m, part)| (m.id, part)), Ok(("qwen4-35b-a3b", Part::Model)));
        // The image file alone, and the model file is the one named.
        let (root, _) = scratch("refusal-images", "");
        install(model, Part::Images, &root);
        let r = upload_refusal(&root, &terms(&root), FIRST, Some(model.images.bytes), u64::MAX, false).unwrap_err();
        assert_eq!(
            r.error,
            "the image file of qwen3.8-27b is installed and checked already; its model file (Qwen3.8-27B-Q4_K_M.gguf, 17005351136 bytes) is the one that is not"
        );
    }

    #[tokio::test]
    async fn the_catalogue_is_listed_with_each_files_name_size_and_state() {
        let (root, script) = scratch("list", "");
        install(first(), Part::Model, &root);
        let (status, body) = answer(api_models_list(State(state(&root, &script))).await).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["experimental"], true);
        let models = body["models"].as_array().unwrap();
        assert_eq!(models.len(), native::CATALOGUE.len());
        assert_eq!(
            (models[0]["id"].as_str(), models[0]["file"].as_str(), models[0]["bytes"].as_u64(), models[0]["state"].as_str()),
            (Some(FIRST), Some("Qwen3.8-27B-Q4_K_M.gguf"), Some(17_005_351_136), Some("installed"))
        );
        assert_eq!((models[1]["id"].as_str(), models[1]["state"].as_str()), (Some("qwen3.8-27b-bf16"), Some("not installed")));
        assert!(models[0]["url"].as_str().unwrap().starts_with("https://huggingface.co/William-WSDS/Qwen3.8-27B-GGUF/resolve/"), "{}", models[0]["url"]);
        // Its image file beside it, with a state of its own.
        let images = &models[0]["images"];
        assert_eq!(
            (images["file"].as_str(), images["bytes"].as_u64(), images["state"].as_str()),
            (Some("mmproj-Qwen3.8-27B-F16.gguf"), Some(927_607_008), Some("not installed"))
        );
        assert!(images["url"].as_str().unwrap().ends_with("/mmproj-Qwen3.8-27B-F16.gguf"), "{images}");
        install(first(), Part::Images, &root);
        let (_, body) = answer(api_models_list(State(state(&root, &script))).await).await;
        assert_eq!(body["models"][0]["images"]["state"], "installed");
        // Every file of the catalogue is told apart by its size: a page finds an upload's model by it.
        let mut sizes: Vec<u64> = body["models"].as_array().unwrap().iter().flat_map(|m| [m["bytes"].as_u64().unwrap(), m["images"]["bytes"].as_u64().unwrap()]).collect();
        sizes.sort_unstable();
        sizes.dedup();
        assert_eq!(sizes.len(), native::CATALOGUE.len() * 2);
    }

    /// Reads the file to its end, as the updater does, and says it is done.
    const TAKES_IT_IN: &str = "cat > \"ROOT/$2.taken\"\necho \"$*\" > \"ROOT/args\"\necho \"$2: installed and verified\"\n";
    /// Refuses after the first bytes, as the updater does for a file that is
    /// not the catalogue's.
    const REFUSES: &str = "head -c 10 > /dev/null\necho 'qwen3.8-27b: reading' >&2\necho 'refused: the file has the size of Qwen3.8-27B-Q4_K_M.gguf and its sha256 is 0011223344556677…, not 4fc2219c0f0335e0…; nothing of it is kept' >&2\nexit 2\n";
    const FAILS: &str = "cat > /dev/null\necho 'writing /embra/data/models/qwen3.8-27b/Qwen3.8-27B-Q4_K_M.gguf.partial: No space left on device (os error 28)' >&2\nexit 1\n";
    /// Writes the model's partial file until its input ends, one process.
    const WRITES_ON: &str = "mkdir -p \"ROOT/$2\" && exec cat > \"ROOT/$2/Qwen3.8-27B-Q4_K_M.gguf.partial\"\n";

    /// DATA with all the room a test's upload asks for: the room is named
    /// here, never read from the host the test runs on.
    const ROOMY: fn() -> std::io::Result<u64> = || Ok(u64::MAX);

    /// The precheck wants the catalogue's size in the header; the stand-in
    /// reads what comes. A short body under the right header is what a test
    /// sends: the route hands over what arrives and the updater judges it.
    #[tokio::test]
    async fn an_upload_is_handed_to_the_updater_and_answered_after_its_last_byte() {
        let (root, script) = scratch("put", TAKES_IT_IN);
        let st = state(&root, &script);
        let body = vec![7u8; 300_000];
        let (status, said) = answer(put_model(&st, FIRST, &sized(first().bytes), Body::from(body.clone()), ROOMY()).await).await;
        assert_eq!(status, StatusCode::CREATED, "{said}");
        assert_eq!(
            (said["model"].as_str(), said["part"].as_str(), said["file"].as_str(), said["bytes"].as_u64()),
            (Some(FIRST), Some("model file"), Some("Qwen3.8-27B-Q4_K_M.gguf"), Some(300_000))
        );
        assert_eq!(std::fs::read(root.join("qwen3.8-27b.taken")).unwrap(), body, "every byte reached the updater");
        assert_eq!(std::fs::read_to_string(root.join("args")).unwrap().trim(), "model-import qwen3.8-27b");

        // An upload of the image file's size is handed over as the image file.
        let (root, script) = scratch("put-images", TAKES_IT_IN);
        let (status, said) = answer(put_model(&state(&root, &script), FIRST, &sized(first().images.bytes), Body::from(body.clone()), ROOMY()).await).await;
        assert_eq!(status, StatusCode::CREATED, "{said}");
        assert_eq!((said["part"].as_str(), said["file"].as_str()), (Some("image file"), Some("mmproj-Qwen3.8-27B-F16.gguf")));
        assert_eq!(std::fs::read_to_string(root.join("args")).unwrap().trim(), "model-import qwen3.8-27b images");

        // A file that is not the catalogue's: the updater's reason, after the whole body was read.
        let (root, script) = scratch("refused", REFUSES);
        let (status, said) = answer(put_model(&state(&root, &script), FIRST, &sized(first().bytes), Body::from(vec![1u8; 500_000]), ROOMY()).await).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(
            said["error"],
            "the file has the size of Qwen3.8-27B-Q4_K_M.gguf and its sha256 is 0011223344556677…, not 4fc2219c0f0335e0…; nothing of it is kept"
        );

        // The updater fails on the way.
        let (root, script) = scratch("failed", FAILS);
        let (status, said) = answer(put_model(&state(&root, &script), FIRST, &sized(first().bytes), Body::from(vec![1u8; 1000]), ROOMY()).await).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert!(said["error"].as_str().unwrap().starts_with("the updater ended with code 1: writing /embra/data/models/"), "{said}");

        // No updater on this machine: said once the client has sent all of it.
        let st = state(&root, Path::new("/nonexistent/embra-update"));
        for (waits, read) in [(false, 64), (true, 0)] {
            let (sent, seen) = crate::backups::tests::counted(64);
            let (status, said) = answer(put_model(&st, FIRST, &crate::backups::tests::sized_by(first().bytes, waits), sent, ROOMY()).await).await;
            assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
            assert!(said["error"].as_str().unwrap().contains("could not be run"), "{said}");
            assert_eq!(seen.load(std::sync::atomic::Ordering::SeqCst), read, "one that waits for the go-ahead sends nothing");
        }

        // A refusal known beforehand: no updater is run for it.
        let (root, script) = scratch("known", TAKES_IT_IN);
        let (status, said) = answer(put_model(&state(&root, &script), "qwen3.8-9b", &sized(10), Body::from(vec![1u8; 10]), ROOMY()).await).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{said}");
        let (status, _) = answer(put_model(&state(&root, &script), FIRST, &sized(10), Body::from(vec![1u8; 10]), ROOMY()).await).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "another size than the catalogue's");
        // DATA without the room: said before a byte is taken.
        let (status, said) = answer(put_model(&state(&root, &script), FIRST, &sized(first().bytes), Body::from(vec![1u8; 10]), Ok(1024)).await).await;
        assert_eq!(status, StatusCode::INSUFFICIENT_STORAGE, "{said}");
        let (status, said) = answer(put_model(&state(&root, &script), FIRST, &sized(first().bytes), Body::from(vec![1u8; 10]), Err(std::io::Error::other("no such filesystem"))).await).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(said["error"], "the room on DATA could not be read: no such filesystem");
        assert!(!root.join("args").exists(), "the updater was not run");
        // The route itself reads the room of the directory it was given.
        let (status, _) = answer(api_model_put(State(state(&root, &script)), UrlPath("qwen3.8-9b".to_string()), sized(10), Body::from(vec![1u8; 10])).await).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    /// A client that goes away in the middle: the updater is ended, and what
    /// it had written of the file goes, since it is no download to go on from.
    #[tokio::test]
    async fn an_interrupted_upload_ends_the_updater_and_leaves_nothing() {
        let (root, script) = scratch("interrupted", WRITES_ON);
        let frames = futures_util::stream::iter(vec![
            Ok::<_, std::io::Error>(axum::body::Bytes::from(vec![5u8; 200_000])),
            Err(std::io::Error::new(std::io::ErrorKind::ConnectionReset, "the browser went away")),
        ]);
        let (status, said) = answer(put_model(&state(&root, &script), FIRST, &sized(first().bytes), Body::from_stream(frames), ROOMY()).await).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(said["error"], "the upload was interrupted; nothing was kept");
        assert!(!first().partial_path(&root).exists(), "what the updater had written is gone");

        // The image file's partial is the one that goes when the upload was its.
        let (root, script) = scratch("interrupted-images", "mkdir -p \"ROOT/$2\" && exec cat > \"ROOT/$2/mmproj-Qwen3.8-27B-F16.gguf.partial\"\n");
        let frames = futures_util::stream::iter(vec![
            Ok::<_, std::io::Error>(axum::body::Bytes::from(vec![5u8; 200_000])),
            Err(std::io::Error::new(std::io::ErrorKind::ConnectionReset, "the browser went away")),
        ]);
        let (status, _) = answer(put_model(&state(&root, &script), FIRST, &sized(first().images.bytes), Body::from_stream(frames), ROOMY()).await).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(first().dir(&root).is_dir() && !first().partial_of(Part::Images, &root).exists(), "what the updater had written is gone");
    }

    #[tokio::test]
    async fn one_upload_at_a_time_and_the_check_says_what_a_put_would_be_told() {
        let (root, script) = scratch("one", TAKES_IT_IN);
        let st = state(&root, &script);
        let check = |st: AppState, id: &'static str, bytes: Option<u64>| async move { answer(check_model(&st, id, bytes, ROOMY())).await };
        let (status, said) = check(st.clone(), FIRST, Some(first().bytes)).await;
        assert_eq!(status, StatusCode::OK, "{said}");
        assert_eq!((said["model"].as_str(), said["part"].as_str(), said["file"].as_str()), (Some(FIRST), Some("model file"), Some("Qwen3.8-27B-Q4_K_M.gguf")));
        let (status, said) = check(st.clone(), FIRST, Some(first().images.bytes)).await;
        assert_eq!(status, StatusCode::OK, "{said}");
        assert_eq!((said["part"].as_str(), said["file"].as_str()), (Some("image file"), Some("mmproj-Qwen3.8-27B-F16.gguf")));
        let (status, said) = check(st.clone(), FIRST, Some(12)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{said}");
        let (status, _) = check(st.clone(), "nothing", Some(12)).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        // The route itself: the same answer for what no room decides.
        let (status, _) = answer(api_model_upload_check(State(st.clone()), UrlPath("nothing".to_string()), Query(UploadCheck { bytes: Some(12) })).await).await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // While one upload holds the door, a second and a check are told so.
        let held = st.model_upload.clone().try_lock_owned().unwrap();
        let (status, said) = check(st.clone(), FIRST, Some(first().bytes)).await;
        assert_eq!((status, said["error"].as_str()), (StatusCode::CONFLICT, Some(BUSY)));
        let (status, said) = answer(put_model(&st, FIRST, &sized(first().bytes), Body::from(vec![1u8; 10]), ROOMY()).await).await;
        assert_eq!((status, said["error"].as_str()), (StatusCode::CONFLICT, Some(BUSY)));
        drop(held);
    }

    /// A model that comes with a policy on its use takes no file before the
    /// operator accepted that policy on this machine: the check and the
    /// upload are both told so before the first byte, with the two
    /// commands, whatever else could be said of the upload, and the updater
    /// is not run. With the acceptance recorded the upload is taken as any
    /// other. The list says each model's licence and how its terms stand.
    #[tokio::test]
    async fn a_model_whose_terms_are_not_accepted_takes_no_upload() {
        let (root, script) = scratch("terms", TAKES_IT_IN);
        let st = state(&root, &script);
        let inkling = native::by_id("inkling-2-mini").unwrap();
        let open = "inkling-2-mini comes with its maker's Model Acceptable Use Policy, which is not accepted on this machine: /native terms inkling-2-mini shows it, and /native accept inkling-2-mini accepts it; nothing was uploaded";
        // Either of its files, a size that is no file's, no size, no room, a job that runs.
        for (bytes, free, job) in [(Some(inkling.bytes), u64::MAX, false), (Some(inkling.images.bytes), u64::MAX, false), (Some(1234), u64::MAX, false), (None, u64::MAX, false), (Some(inkling.bytes), 0, true)] {
            let r = upload_refusal(&root, &terms(&root), inkling.id, bytes, free, job).unwrap_err();
            assert_eq!((r.status, r.error.as_str()), (StatusCode::FORBIDDEN, open), "{bytes:?}");
        }
        let (status, said) = answer(check_model(&st, inkling.id, Some(inkling.bytes), ROOMY())).await;
        assert_eq!((status, said["error"].as_str()), (StatusCode::FORBIDDEN, Some(open)));
        let (status, said) = answer(put_model(&st, inkling.id, &sized(inkling.images.bytes), Body::from(vec![1u8; 10]), ROOMY()).await).await;
        assert_eq!((status, said["error"].as_str()), (StatusCode::FORBIDDEN, Some(open)));
        assert!(!root.join("args").exists(), "the updater was not run");
        // An acceptance of another date of the policy is not this release's.
        std::fs::create_dir_all(terms(&root)).unwrap();
        std::fs::write(native::terms_path(&terms(&root), inkling), "policy=Model Acceptable Use Policy\nreviewed=March 1, 2026\nat=5\nby=command\n").unwrap();
        let (status, _) = answer(check_model(&st, inkling.id, Some(inkling.bytes), ROOMY())).await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        let listed = |body: &Value, at: usize| (body["models"][at]["id"].as_str().map(str::to_string), body["models"][at]["licence"].as_str().map(str::to_string), body["models"][at]["terms"].as_str().map(str::to_string));
        let row = |id: &str, licence: &str, terms: &str| (Some(id.to_string()), Some(licence.to_string()), Some(terms.to_string()));
        let (_, body) = answer(api_models_list(State(st.clone())).await).await;
        assert_eq!(listed(&body, 0), row(FIRST, "Apache-2.0", "none"));
        assert_eq!(listed(&body, 2), row("inkling-2-mini", "Apache-2.0, with its maker's Model Acceptable Use Policy", "not accepted"));

        // Accepted: the check passes, and the upload is handed to the updater.
        native::accept_terms(inkling, &terms(&root), 1_764_183_000, "command").unwrap().expect("a record");
        let (status, said) = answer(check_model(&st, inkling.id, Some(inkling.bytes), ROOMY())).await;
        assert_eq!(status, StatusCode::OK, "{said}");
        let (status, said) = answer(put_model(&st, inkling.id, &sized(inkling.images.bytes), Body::from(vec![1u8; 10]), ROOMY()).await).await;
        assert_eq!(status, StatusCode::CREATED, "{said}");
        assert_eq!(std::fs::read_to_string(root.join("args")).unwrap().trim(), "model-import inkling-2-mini images");
        let (_, body) = answer(api_models_list(State(st)).await).await;
        assert_eq!(listed(&body, 2), row("inkling-2-mini", "Apache-2.0, with its maker's Model Acceptable Use Policy", "accepted"));
        // A model with its licence alone never meets the question.
        assert!(upload_refusal(&root, &terms(&root), FIRST, Some(first().bytes), u64::MAX, false).is_ok());
    }

    #[test]
    fn the_updater_is_given_model_import_and_the_id_and_never_the_token() {
        let images = import_command(Path::new(crate::backups::UPDATER), first(), Part::Images);
        assert_eq!(images.as_std().get_args().collect::<Vec<_>>(), ["model-import", FIRST, "images"]);
        let cmd = import_command(Path::new(crate::backups::UPDATER), first(), Part::Model);
        let std_cmd = cmd.as_std();
        assert_eq!(std_cmd.get_program(), crate::backups::UPDATER);
        assert_eq!(std_cmd.get_args().collect::<Vec<_>>(), ["model-import", FIRST]);
        let envs: Vec<_> = std_cmd.get_envs().collect();
        assert_eq!(envs, [(std::ffi::OsStr::new(crate::access::TOKEN_ENV), None)], "the token is taken out and nothing is added");
    }

    /// The page finds which model's which file a picked file is in what
    /// `GET /api/models` serves: the keys the script reads are the keys the
    /// route writes (`the_catalogue_is_listed_with_each_files_name_size_and_state`),
    /// and it looks for the size before the name.
    #[test]
    fn the_page_reads_the_keys_the_list_serves_and_finds_a_file_by_its_size_first() {
        let script = std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("../embra-web-ui/assets/embra-term.js")).expect("the page's script");
        for read in [
            "files.push({ id: m.id, images: false, file: m.file, bytes: m.bytes });",
            "if (m.images) files.push({ id: m.id, images: true, file: m.images.file, bytes: m.images.bytes });",
            "const model = files.find((f) => f.bytes === file.size) || (named.length === 1 ? named[0] : null);",
            "const route = \"/api/models/\" + encodeURIComponent(model.id);",
        ] {
            assert_eq!(script.matches(read).count(), 1, "{read}");
        }
    }

    /// The upload's rules are the updater's, each written twice: the
    /// command, the reserve, and the answer for a model that is there.
    #[test]
    fn the_uploads_rules_are_the_updaters() {
        let read = |rel: &str| std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join(rel)).unwrap_or_else(|e| panic!("{rel}: {e}"));
        let cli = read("embra-update/src/cli.rs");
        assert!(cli.contains("\"model-import\" =>"), "the updater has its model-import command");
        assert!(cli.contains("word == \"images\""), "and takes the word images after the model for its image file");
        let models = read("embra-update/src/models.rs");
        assert!(models.contains("enough_space(free, file.bytes, RESERVE_BYTES)"), "the updater holds the same reserve for a model's file");
        assert!(models.contains("is installed and verified; nothing to do"), "the updater takes no second file for an installed model");
        assert_eq!(MODELS_ROOT, "/embra/data/models");
    }
}
