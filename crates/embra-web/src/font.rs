//! `POST /api/font`: the font picker's door.
//!
//! One font and one size are in force for the whole machine
//! (`embra_tools_core::font`): one line on STATE, `<name> <size>`. This
//! service reads the file for every page it serves (`assets::static_handler`
//! writes the font, the size and the two variables the stylesheet and the
//! terminal read onto the page's root) and for every status answer, and this
//! route writes it. The brain's `/font` writes the same file. The picker
//! comes here and not to the console for the theme picker's reasons: it must
//! work at a selector of the first-boot wizard, from a browser that only
//! observes, and while a turn runs.

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use embra_tools_core::font::{self, Change};
use serde_json::{Value, json};

use crate::state::AppState;

fn refusal(status: StatusCode, said: String) -> Response {
    (status, Json(json!({ "error": said }))).into_response()
}

fn names() -> String {
    font::FONTS.iter().map(|f| f.name).collect::<Vec<_>>().join(", ")
}

const SHAPE: &str = "{\"font\": \"<name>\", \"size\": <pixels>}, either or both";

/// Store the font, the size or both that the body names:
/// `{"font": "<name>", "size": <pixels>}`. What the body leaves out is kept.
pub async fn api_font_set(State(st): State<AppState>, Json(body): Json<Value>) -> Response {
    let name = match body.get("font") {
        None | Some(Value::Null) => None,
        Some(Value::String(name)) => match font::find(name) {
            Some(found) => Some(found.name),
            None => {
                return refusal(StatusCode::BAD_REQUEST, format!("{}; the fonts are {}", font::no_such_font(name), names()));
            }
        },
        Some(_) => return refusal(StatusCode::BAD_REQUEST, format!("the font is a name: {SHAPE}")),
    };
    let size = match body.get("size") {
        None | Some(Value::Null) => None,
        Some(size) => match size.as_u64().and_then(|n| u16::try_from(n).ok()).filter(|s| (font::SIZE_MIN..=font::SIZE_MAX).contains(s)) {
            Some(size) => Some(size),
            None => return refusal(StatusCode::BAD_REQUEST, font::size_bounds()),
        },
    };
    let change = match (name, size) {
        (Some(name), Some(size)) => Change::Both(name, size),
        (Some(name), None) => Change::Font(name),
        (None, Some(size)) => Change::Size(size),
        (None, None) => return refusal(StatusCode::BAD_REQUEST, format!("the body names no font and no size: {SHAPE}")),
    };
    let file = st.font_file.clone();
    // A write, a sync and a rename: off the async threads.
    let written = tokio::task::spawn_blocking(move || font::write(&file, change)).await;
    match written {
        Ok(Ok(look)) => Json(json!({ "font": look.font.name, "size": look.size })).into_response(),
        Ok(Err(e)) if e.kind() == std::io::ErrorKind::InvalidInput => refusal(StatusCode::BAD_REQUEST, e.to_string()),
        Ok(Err(e)) => refusal(StatusCode::INTERNAL_SERVER_ERROR, format!("the font could not be stored: {e}")),
        Err(e) => refusal(StatusCode::INTERNAL_SERVER_ERROR, format!("the font could not be stored: {e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn answer(resp: Response) -> (StatusCode, Value) {
        let status = resp.status();
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        (status, serde_json::from_slice(&body).unwrap())
    }

    async fn page(st: AppState) -> String {
        let page = crate::assets::static_handler(State(st), axum::http::Uri::from_static("/embraOS")).await;
        let page = axum::body::to_bytes(page.into_body(), usize::MAX).await.unwrap();
        String::from_utf8(page.to_vec()).unwrap()
    }

    #[tokio::test]
    async fn a_font_and_a_size_are_stored_and_the_status_and_the_page_name_them() {
        let (st, _input) = AppState::stub();
        let (status, said) = answer(api_font_set(State(st.clone()), Json(json!({ "font": "plex", "size": 18 }))).await).await;
        assert_eq!((status, &said), (StatusCode::OK, &json!({ "font": "plex", "size": 18 })));
        assert_eq!(std::fs::read_to_string(&*st.font_file).unwrap(), "plex 18\n");

        let Json(status) = crate::status::api_status(State(st.clone())).await;
        assert_eq!((&status["font"], &status["font_size"]), (&json!("plex"), &json!(18)));
        let page = page(st).await;
        // The theme stays first on the root: a page reads it there.
        assert!(
            page.contains(&format!(
                "<html data-theme=\"{}\" data-font=\"plex\" data-font-size=\"18\" style=\"--term-fs:18px;--font-scale:1.2\" lang=\"en\">",
                embra_tools_core::theme::DEFAULT
            )),
            "{}",
            &page[..page.len().min(300)]
        );
    }

    #[tokio::test]
    async fn a_size_alone_keeps_the_font_and_a_font_alone_keeps_the_size() {
        let (st, _input) = AppState::stub();
        let (status, said) = answer(api_font_set(State(st.clone()), Json(json!({ "font": "atkinson" }))).await).await;
        assert_eq!((status, &said), (StatusCode::OK, &json!({ "font": "atkinson", "size": font::DEFAULT_SIZE })));
        let (status, said) = answer(api_font_set(State(st.clone()), Json(json!({ "size": 24 }))).await).await;
        assert_eq!((status, &said), (StatusCode::OK, &json!({ "font": "atkinson", "size": 24 })));
        let (status, said) = answer(api_font_set(State(st.clone()), Json(json!({ "font": "SOURCE", "size": null }))).await).await;
        assert_eq!((status, &said), (StatusCode::OK, &json!({ "font": "source", "size": 24 })));
        assert_eq!(std::fs::read_to_string(&*st.font_file).unwrap(), "source 24\n");
    }

    #[tokio::test]
    async fn a_machine_that_has_stored_no_font_is_on_the_default_and_its_page_draws_as_it_always_has() {
        let (st, _input) = AppState::stub();
        assert!(!st.font_file.exists());
        let Json(status) = crate::status::api_status(State(st.clone())).await;
        assert_eq!((&status["font"], &status["font_size"]), (&json!(font::DEFAULT), &json!(font::DEFAULT_SIZE)));
        let page = page(st).await;
        assert!(
            page.contains("data-font=\"system\" data-font-size=\"15\" style=\"--term-fs:15px;--font-scale:1\" lang=\"en\">"),
            "{}",
            &page[..page.len().min(300)]
        );
    }

    #[tokio::test]
    async fn what_is_no_font_or_no_size_of_the_bounds_is_refused_and_nothing_is_written() {
        let (st, _input) = AppState::stub();
        for body in [json!({ "font": "comic" }), json!({ "font": "../plex" }), json!({ "font": "" }), json!({ "font": "plex x", "size": 18 })] {
            let (status, said) = answer(api_font_set(State(st.clone()), Json(body.clone())).await).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
            let said = said["error"].as_str().expect("an error");
            assert!(said.starts_with("no font is called ") && said.ends_with("; the fonts are system, jetbrains, plex, atkinson, source"), "{said}");
        }
        for body in [json!({ "size": 11 }), json!({ "size": 33 }), json!({ "size": 18.5 }), json!({ "size": "18" }), json!({ "size": -1 }), json!({ "font": "plex", "size": 70000 })] {
            let (status, said) = answer(api_font_set(State(st.clone()), Json(body.clone())).await).await;
            assert_eq!((status, said["error"].as_str()), (StatusCode::BAD_REQUEST, Some(font::size_bounds().as_str())), "{body}");
        }
        for body in [json!({}), json!({ "font": null, "size": null }), json!({ "name": "plex" })] {
            let (status, said) = answer(api_font_set(State(st.clone()), Json(body.clone())).await).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
            assert!(said["error"].as_str().unwrap().starts_with("the body names no font and no size: "), "{said}");
        }
        let (status, said) = answer(api_font_set(State(st.clone()), Json(json!({ "font": 3 }))).await).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(said["error"].as_str().unwrap().starts_with("the font is a name: "), "{said}");
        assert!(!st.font_file.exists());
    }

    #[tokio::test]
    async fn a_font_that_cannot_be_stored_is_said_and_is_no_success() {
        let (mut st, _input) = AppState::stub();
        st.font_file = std::sync::Arc::from(st.font_file.parent().unwrap().join("no-such-directory").join("font").as_path());
        let (status, said) = answer(api_font_set(State(st), Json(json!({ "font": font::DEFAULT }))).await).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert!(said["error"].as_str().unwrap().starts_with("the font could not be stored: "), "{said}");
    }
}
