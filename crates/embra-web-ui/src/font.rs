//! The page's font and the size of its text.
//!
//! One font at one size is in force for the whole machine
//! (`embra_tools_core::font`). embra-web writes them into the page it
//! serves, as `data-font` and `data-font-size` on the root and the two
//! variables the stylesheet and the terminal read (`--term-fs`,
//! `--font-scale`) in its style, so the first paint is already in them; an
//! open page follows a change at its next status poll (`follow`). The
//! families and the sizes are the stylesheet's: showing a font is setting
//! the attributes and the variables. Two things draw outside the
//! stylesheet and are told: the terminal (`embraTermApplyFont`, which
//! measures its cells again and fits its grid) and the activity strip,
//! which reads the page's lettering when the theme's count moves.
//!
//! The picker is the operator's way to choose, as the theme's is: a press
//! shows a font or a size on this page alone, Apply stores both for the
//! machine (`POST /api/font`), and leaving any other way puts back what was
//! shown before. It types nothing into the console, so it works from a
//! browser that only observes, while a turn runs and before the first
//! session.

use std::cell::Cell;

use embra_tools_core::font::{self as fonts, FONTS, Look, SIZE_MAX, SIZE_MIN};
use leptos::prelude::*;
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::spawn_local;

#[wasm_bindgen]
extern "C" {
    /// The terminal takes the font and the size now on the page's root.
    #[wasm_bindgen(js_name = embraTermApplyFont)]
    fn apply_to_terminal() -> js_sys::Promise;
}

thread_local! {
    static PREVIEWING: Cell<bool> = const { Cell::new(false) };
}

fn root() -> Option<web_sys::Element> {
    web_sys::window()?.document()?.document_element()
}

/// The font and the size the page shows.
pub fn shown() -> Look {
    let Some(root) = root() else { return Look::default() };
    Look {
        font: root.get_attribute("data-font").and_then(|name| fonts::find(&name)).unwrap_or_else(fonts::default_font),
        size: root.get_attribute("data-font-size").and_then(|size| fonts::parse_size(&size)).unwrap_or(fonts::DEFAULT_SIZE),
    }
}

/// Show `look` on this page.
pub fn show(look: Look) {
    let Some(root) = root() else { return };
    if shown() == look {
        return;
    }
    let _ = root.set_attribute("data-font", look.font.name);
    let _ = root.set_attribute("data-font-size", &look.size.to_string());
    // The root's style carries the two variables and nothing else, as
    // embra-web serves it.
    let _ = root.set_attribute("style", &look.root_style());
    // The terminal loads the font's faces before it takes them; nothing
    // here waits for it.
    let _ = apply_to_terminal();
    crate::theme::look_changed();
}

/// Follow the machine's font and size as a status answer names them. Not
/// while the picker is open: what it shows is the operator's, until Apply
/// or Cancel.
pub fn follow(stored: &str, size: u16) {
    if PREVIEWING.with(Cell::get) {
        return;
    }
    if let Some(font) = fonts::find(stored)
        && (SIZE_MIN..=SIZE_MAX).contains(&size)
    {
        show(Look { font, size });
    }
}

/// Store `name` and `size` as the machine's font and size.
async fn store(name: &'static str, size: u16) -> Result<(), String> {
    let request = gloo_net::http::Request::post("/api/font")
        .json(&serde_json::json!({ "font": name, "size": size }))
        .map_err(|e| format!("the request could not be built: {e}"))?;
    let response = request.send().await.map_err(|e| format!("the web console did not answer: {e}"))?;
    if response.ok() {
        return Ok(());
    }
    let status = response.status();
    let said = response
        .json::<serde_json::Value>()
        .await
        .ok()
        .and_then(|body| body.get("error").and_then(|e| e.as_str()).map(str::to_string));
    Err(said.unwrap_or_else(|| format!("the web console answered {status}")))
}

fn focus_the_chosen_card() {
    if let Some(card) = web_sys::window()
        .and_then(|w| w.document())
        .and_then(|d| d.query_selector(".font-card[aria-checked=\"true\"]").ok().flatten())
        .and_then(|e| e.dyn_into::<web_sys::HtmlElement>().ok())
    {
        let _ = card.focus();
    }
}

/// The font picker: a modal on the desktop page and the display console,
/// a sheet on the phone's page. Mounted while `open` is true.
#[component]
pub fn FontPicker(open: RwSignal<bool>, #[prop(optional)] sheet: bool) -> impl IntoView {
    let before = shown();
    let font = RwSignal::new(before.font.name);
    let size = RwSignal::new(before.size);
    let error = RwSignal::new(None::<String>);
    let busy = RwSignal::new(false);
    // However the picker goes away (Cancel, Escape, a press beside it), the
    // page goes back to what it showed, unless Apply stored the choice.
    let applied = RwSignal::new(false);
    PREVIEWING.with(|p| p.set(true));
    on_cleanup(move || {
        if !applied.get_untracked() {
            show(before);
        }
        PREVIEWING.with(|p| p.set(false));
    });
    // The keyboard starts on the font in use, so Escape and the arrow of a
    // screen reader have somewhere to be.
    gloo_timers::callback::Timeout::new(0, focus_the_chosen_card).forget();

    let preview = move || {
        if let Some(chosen) = fonts::find(font.get_untracked()) {
            show(Look { font: chosen, size: size.get_untracked() });
        }
    };
    let step = move |by: i32| {
        size.update(|s| *s = stepped(*s, by));
        preview();
    };
    let cancel = move || open.set(false);
    let apply = move || {
        let (name, chosen_size) = (font.get_untracked(), size.get_untracked());
        if name == before.font.name && chosen_size == before.size {
            open.set(false);
            return;
        }
        busy.set(true);
        error.set(None);
        spawn_local(async move {
            match store(name, chosen_size).await {
                Ok(()) => {
                    applied.set(true);
                    open.set(false);
                }
                Err(said) => {
                    error.set(Some(format!("Not stored: {said}.")));
                    busy.set(false);
                }
            }
        });
    };
    let on_key = move |ev: leptos::ev::KeyboardEvent| {
        if ev.key() == "Escape" {
            ev.prevent_default();
            cancel();
        }
    };

    // A card carries its font's `data-font`: the samples inside it are drawn
    // in the pair it offers.
    let cards = move || {
        FONTS
            .iter()
            .map(|offered| {
                let chosen = move || font.get() == offered.name;
                view! {
                    <button type="button" class="font-card" data-font=offered.name role="radio"
                        aria-checked=move || chosen().to_string()
                        on:click=move |_| {
                            font.set(offered.name);
                            preview();
                        }>
                        <span class="fc-name">{offered.name}</span>
                        <span class="fc-sans">{SANS_SAMPLE}</span>
                        <span class="fc-mono">{MONO_SAMPLE}</span>
                        <span class="fc-note">{offered.note}</span>
                        <span class="fc-mark">{move || mark(offered.name, before.font.name, font.get())}</span>
                    </button>
                }
            })
            .collect_view()
    };
    // The bounds' comparisons are in braces: a view ends a tag at its first
    // `>`, and an unbraced `>=` cut the + button there (embra-web's
    // view_contract.rs).
    let sizes = move || {
        view! {
            <div class="font-size" role="group" aria-label="Size of the text">
                <span class="fs-label">"Size"</span>
                <button type="button" class="btn ghost fs-step" aria-label="Smaller"
                    disabled={move || size.get() <= SIZE_MIN} on:click=move |_| step(-1)>"−"</button>
                <span class="fs-value" aria-live="polite">{move || format!("{} px", size.get())}</span>
                <button type="button" class="btn ghost fs-step" aria-label="Larger"
                    disabled={move || size.get() >= SIZE_MAX} on:click=move |_| step(1)>"+"</button>
                <span class="fs-mark">{move || size_mark(before.size, size.get())}</span>
            </div>
        }
    };
    let said = move || error.get().map(|text| view! { <div class="m-error" role="alert">{text}</div> });

    if sheet {
        view! {
            <div class="sheet-bg" on:click=move |_| cancel() on:keydown=on_key>
                <div class="sheet fonts" role="dialog" aria-modal="true" aria-label="Font"
                    on:click=move |e: leptos::ev::MouseEvent| e.stop_propagation()>
                    <div class="sheet-head">
                        <span class="sheet-title">"Font"</span>
                        <button class="sheet-close" aria-label="Close" on:click=move |_| cancel()>"×"</button>
                    </div>
                    <div class="sheet-body">
                        {sizes}
                        <div class="font-grid" role="radiogroup" aria-label="Fonts">{cards}</div>
                        {said}
                        <div class="font-actions">
                            <span class="m-hint">{NOTE}</span>
                            <button class="sheet-action" disabled=move || busy.get()
                                on:click=move |_| apply()>"Apply"</button>
                        </div>
                    </div>
                </div>
            </div>
        }
        .into_any()
    } else {
        view! {
            <div class="palette-bg" on:click=move |_| cancel() on:keydown=on_key>
                <div class="modal fonts" role="dialog" aria-modal="true" aria-label="Font"
                    on:click=move |e: leptos::ev::MouseEvent| e.stop_propagation()>
                    <div class="m-head"><b>"Font"</b><code>"/font"</code></div>
                    <div class="m-note">{NOTE}</div>
                    <div class="m-body">
                        {sizes}
                        <div class="font-grid" role="radiogroup" aria-label="Fonts">{cards}</div>
                    </div>
                    {said}
                    <div class="m-actions">
                        <button class="btn ghost" on:click=move |_| cancel()>"Cancel"</button>
                        <button class="btn" disabled=move || busy.get() on:click=move |_| apply()>"Apply"</button>
                    </div>
                </div>
            </div>
        }
        .into_any()
    }
}

/// What the picker says of itself.
const NOTE: &str = "One font and one size for the whole machine: every browser, the phone's page and the display follow. A press shows a font or a size on this page; Apply keeps both.";

/// A card's two lines, each in one face of the pair: the page's text, and
/// the terminal's and code's, where the characters that are easy to take
/// for one another stand side by side.
const SANS_SAMPLE: &str = "Sphinx of black quartz, judge my vow";
const MONO_SAMPLE: &str = "let id = [0O, 1lI]; // ok";

/// A size one step up or down, within the bounds.
fn stepped(size: u16, by: i32) -> u16 {
    let next = i32::from(size) + by;
    next.clamp(i32::from(SIZE_MIN), i32::from(SIZE_MAX)) as u16
}

/// The line under a card: which font the machine is on, and which one the
/// page is showing for now.
fn mark(card: &str, in_use: &str, chosen: &str) -> &'static str {
    match (card == in_use, card == chosen) {
        (true, true) => "in use",
        (true, false) => "in use until Apply",
        (false, true) => "shown now",
        (false, false) => "",
    }
}

/// The line beside the size: the machine's size while another is shown.
fn size_mark(in_use: u16, chosen: u16) -> String {
    if in_use == chosen { "in use".to_string() } else { format!("{in_use} px in use until Apply") }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_card_says_which_font_is_in_use_and_which_is_only_shown() {
        assert_eq!(mark("system", "system", "system"), "in use");
        assert_eq!(mark("system", "system", "plex"), "in use until Apply");
        assert_eq!(mark("plex", "system", "plex"), "shown now");
        assert_eq!(mark("source", "system", "plex"), "");
        assert_eq!(size_mark(15, 15), "in use");
        assert_eq!(size_mark(15, 18), "15 px in use until Apply");
    }

    #[test]
    fn a_step_stays_within_the_bounds() {
        assert_eq!(stepped(15, 1), 16);
        assert_eq!(stepped(15, -1), 14);
        assert_eq!(stepped(SIZE_MAX, 1), SIZE_MAX);
        assert_eq!(stepped(SIZE_MIN, -1), SIZE_MIN);
    }
}
