//! The swarm page held to what it promises (embraOS-Epoch-Swarm,
//! experimental).
//!
//! The page shows text that other machines wrote, on an origin that holds
//! the console's sockets, and it is drawn on the display console too,
//! which opens no list for a control. What follows from that is read here
//! from the page's own source and from the stylesheet: what a peer sent
//! is put on the page as text and never as markup or as a link; no
//! control is one the display cannot draw; no box of the page grows with
//! what it holds; a kind of message has one colour and one mark on every
//! page, which hold their contrast in every theme; and the words the
//! server, the banner and the page have for the page's path are one.
//!
//! The stylesheet's general rules (a colour is a token, no text under
//! twelve pixels, none dimmed by opacity, every size of the page's scale)
//! are `theme_contract`'s and `font_contract`'s, which run over every rule
//! and so over the page's. These tests live in this crate because CI runs
//! its tests and not the page's.

use std::path::{Path, PathBuf};

use embra_tools_core::swarm::{KIND_SLOTS, KIND_UNDECLARED};

use crate::theme_contract::{GROUNDS, blocks, colour, contrast, rules};

/// The swarm page's Rust files, by their names under the UI's `src`.
fn sources() -> Vec<(String, String)> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../embra-web-ui/src/swarm");
    let mut files: Vec<PathBuf> = std::fs::read_dir(&dir)
        .unwrap_or_else(|e| panic!("{}: {e}", dir.display()))
        .map(|entry| entry.expect("a directory entry").path())
        .filter(|path| path.extension().is_some_and(|x| x == "rs"))
        .collect();
    files.sort();
    assert!(files.len() >= 5, "the page's files were read: {files:?}");
    files
        .into_iter()
        .map(|path| {
            let name = format!("swarm/{}", path.file_name().unwrap().to_string_lossy());
            let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
            (name, text)
        })
        .collect()
}

/// The source without its comments: a rule's own words in a comment are
/// no use of what it forbids.
fn code(source: &str) -> String {
    source.lines().filter(|line| !line.trim_start().starts_with("//")).collect::<Vec<_>>().join("\n")
}

fn rule(selector: &str) -> String {
    rules().into_iter().find(|(at, s, _)| at.is_empty() && s == selector).map(|(_, _, declarations)| declarations).unwrap_or_else(|| panic!("a rule for `{selector}`"))
}

fn declared(declarations: &str, property: &str) -> Option<String> {
    declarations.split(';').rev().find_map(|d| d.split_once(':').filter(|(p, _)| p.trim() == property).map(|(_, v)| v.trim().to_string()))
}

/// The page's path is one word: where the server serves the app, what
/// the banner prints, and what the page itself takes for its own.
#[test]
fn the_swarm_pages_path_is_one_word_in_the_banner_the_server_and_the_page() {
    let page = sources().into_iter().find(|(name, _)| name == "swarm/mod.rs").expect("the page's root").1;
    assert!(page.contains(&format!("pub const PATH: &str = \"{}\";", embra_boot::web::SWARM_PATH)), "the page's own path is the contract's");
    // The link back names the console's path, and each link is built from this machine's own host and the door's port.
    assert!(page.contains(&format!("other_door(status.console_page.as_ref()?.port, \"{}\")", embra_boot::web::CONSOLE_PATH)), "the console's path is the contract's");
    assert_eq!(crate::assets::Door::Swarm.page().path(), embra_boot::web::SWARM_PATH);
    assert_eq!(embra_boot::web::swarm_urls("t", &[])[0].url, format!("https://localhost:{}{}?token=t", embra_boot::web::SWARM_PORT, embra_boot::web::SWARM_PATH));
}

/// What another machine wrote reaches the page as text. No view of the
/// page sets markup from a string, and the one link it draws is to this
/// machine's own console: built from the host the page was reached at
/// and the web console's own port and path, with nothing of the feed in
/// it. A machine that is heard is never a link: its address would lead
/// an operator to a foreign page behind a certificate warning like this
/// machine's own.
#[test]
fn the_swarm_page_writes_what_other_machines_sent_as_text() {
    let mut links = Vec::new();
    for (name, source) in sources() {
        let code = code(&source);
        for forbidden in ["inner_html", "set_inner_html", "outer_html", "insert_adjacent_html", "document.write", "eval("] {
            assert!(!code.contains(forbidden), "{name} uses {forbidden}");
        }
        for (number, line) in code.lines().enumerate() {
            if line.contains("href") || line.contains("src=") || line.contains("action=") {
                links.push(format!("{name}: {}", line.trim()));
            }
            assert!(!line.contains("window.open") && !line.contains("set_href") && !line.contains("location().assign"), "{name}:{number} navigates: {line}");
        }
    }
    assert_eq!(
        links,
        [
            "swarm/mod.rs: <img class=\"logo\" src=\"/assets/embra-logo.png\" alt=\"embraOS\" />",
            "swarm/mod.rs: <a class=\"btn ghost to-console\" href=url>\"The console\"</a>",
        ],
        "every address the page loads or links to"
    );
    // That link's URL is this machine's host and the status answer's port, and nothing else is made into one.
    let page = sources().into_iter().find(|(name, _)| name == "swarm/mod.rs").unwrap().1;
    assert!(page.contains("let host = web_sys::window()?.location().hostname().ok()?;"));
    assert!(page.contains("Some(format!(\"https://{host}:{port}{path}\"))"));
    assert_eq!(code(&page).matches("other_door(").count(), 3, "its definition, the console's page and the swarm page's own");
}

/// The display console draws no list or picker a control opens (its
/// launcher has none), so the page is made of buttons and plain fields.
#[test]
fn the_swarm_page_draws_no_control_whose_popup_the_launcher_would_draw() {
    for (name, source) in sources() {
        let code = code(&source);
        for forbidden in [
            "<select", "<datalist", "<option", "type=\"date\"", "type=\"time\"", "type=\"datetime-local\"", "type=\"month\"", "type=\"week\"", "type=\"color\"", "type=\"file\"", "type=\"range\"", "type=\"number\"",
            "window.confirm", "window.prompt", "window.alert", "confirm_with_message", "prompt_with_message", "alert_with_message",
        ] {
            assert!(!code.contains(forbidden), "{name} draws {forbidden}");
        }
    }
}

/// Nothing a peer sends widens the page or lengthens a column past the
/// window: the page's flex items and grid tracks say that they may be
/// smaller than what they hold (a track and a flex item are never
/// smaller than their content unless they say so), and the one scroller
/// is the page's own.
#[test]
fn the_swarm_pages_boxes_never_grow_with_what_they_hold() {
    for (selector, properties) in [
        (".swarm", &["min-height", "min-width"][..]),
        (".sw-main", &["min-height", "min-width"][..]),
        (".sw-col", &["min-height", "min-width"][..]),
        (".sw-card", &["min-width"][..]),
        (".sw-epoch", &["min-width"][..]),
        (".sw-field", &["min-width"][..]),
        (".sw-wire-row", &["min-width"][..]),
    ] {
        let declarations = rule(selector);
        for property in properties {
            assert_eq!(declared(&declarations, property).as_deref(), Some("0"), "`{selector}` says {property}: 0");
        }
    }
    for selector in [".sw-cols", ".sw-epoch .sw-cols", ".swarm.narrow .sw-cols"] {
        let columns = declared(&rule(selector), "grid-template-columns").unwrap_or_else(|| panic!("`{selector}` sets its columns"));
        let tracks: Vec<&str> = columns.split("minmax(").skip(1).collect();
        assert!(!tracks.is_empty() && columns.starts_with("minmax(") && tracks.iter().all(|track| track.starts_with("0,")), "`{selector}`: every track may be narrower than what it holds: {columns}");
    }
    assert_eq!(declared(&rule(".sw-main"), "overflow-y").as_deref(), Some("auto"));
    // Text of a peer's wraps where it has no room.
    for selector in [".sw-card", ".sw-said-line", ".sw-goal", ".sw-wire-text", ".sw-pre", ".sw-facts dd"] {
        assert_eq!(declared(&rule(selector), "overflow-wrap").as_deref(), Some("anywhere"), "`{selector}`");
    }
}

/// The conversation's column stays mounted while another tab is shown
/// where the window is narrow, so that its timeline lives: it is hidden,
/// by a rule that outranks the column's own `display`. A rule of the same
/// rank written before the column's loses to it, and the conversation is
/// then drawn under every tab. And the pane, which is the phone page's
/// conversation in a box of this page's, takes the box's height and not
/// the window's.
#[test]
fn the_conversations_column_is_hidden_where_it_is_not_shown_and_the_pane_takes_its_boxes_height() {
    assert_eq!(declared(&rule(".swarm .sw-hidden"), "display").as_deref(), Some("none"));
    assert!(declared(&rule(".sw-col"), "display").is_some(), "the column has a display of its own, which a rule of one class would lose to");
    assert!(!rules().iter().any(|(_, selector, _)| selector == ".sw-hidden"), "a rule of one class alone is outranked by none and overridden by any later one");
    let views = sources().into_iter().find(|(name, _)| name == "swarm/epoch.rs").unwrap().1;
    assert!(views.contains("<div class=\"sw-col sw-col-pane\" class:sw-hidden=move || narrow() && shown() != Tab::Talk>"));
    let pane = rule(".chat-app.pane");
    assert_eq!((declared(&pane, "height").as_deref(), declared(&pane, "min-height").as_deref(), declared(&pane, "min-width").as_deref()), (Some("100%"), Some("0"), Some("0")));
    assert!(declared(&pane, "grid-template-rows").is_some_and(|rows| rows.contains("minmax(0, 1fr)")), "the timeline's row may be shorter than the timeline");
    // The composer's slash button opens a sheet only the phone's page has.
    assert_eq!(declared(&rule(".chat-app.pane .ci-slash"), "display").as_deref(), Some("none"));
}

/// A kind of message has one colour and one mark on every page of every
/// instance. The stylesheet's five colour classes are the five slots'
/// tokens, in the slots' order; a kind no frame declares has the dim
/// token. Each holds 3:1 against every ground it is drawn on in every
/// theme (WCAG 2.1, 1.4.11: a mark is a shape that carries meaning), the
/// five are five different colours in every theme, and none is a colour
/// that says a state.
#[test]
fn the_kind_classes_are_the_slots_tokens_in_their_order_and_hold_their_contrast_in_every_theme() {
    for (slot, token) in KIND_SLOTS.iter().enumerate() {
        assert_eq!(declared(&rule(&format!(".sw-kind.k{slot} .sw-mark")), "color"), Some(format!("var({token})")), "slot {slot}");
    }
    assert_eq!(declared(&rule(".sw-kind.kx .sw-mark"), "color"), Some(format!("var({KIND_UNDECLARED})")));
    assert!(!rules().iter().any(|(_, selector, _)| selector.starts_with(&format!(".sw-kind.k{}", KIND_SLOTS.len()))), "no class for a slot that is none");
    // The mark is drawn in the class's colour, and every mark has its shape.
    assert_eq!(declared(&rule(".sw-kind .sw-mark"), "background").as_deref(), Some("currentColor"));
    for mark in ["m-dot", "m-ring", "m-diamond", "m-triangle", "m-bar", "m-hollow"] {
        assert!(!rule(&format!(".sw-mark.{mark}")).is_empty(), "{mark}");
    }
    // The kind's word is text in the page's own colour, whatever the kind.
    assert_eq!(declared(&rule(".sw-kind"), "color").as_deref(), Some("var(--txt)"));

    let themes = blocks();
    assert!(themes.len() >= 8, "the themes were read");
    for (theme, tokens) in &themes {
        let name = |token: &str| token.trim_start_matches("--").to_string();
        let mut seen = Vec::new();
        for token in KIND_SLOTS.iter().chain([&KIND_UNDECLARED]) {
            let mark = colour(tokens, &name(token));
            for ground in GROUNDS {
                let ratio = contrast(mark, colour(tokens, ground));
                assert!(ratio >= 3.0, "{theme}: {token} on --{ground} is {ratio:.2}:1");
            }
            seen.push(tokens[&name(token)].to_ascii_lowercase());
        }
        let slots = &seen[..KIND_SLOTS.len()];
        assert_eq!(slots.iter().collect::<std::collections::BTreeSet<_>>().len(), KIND_SLOTS.len(), "{theme}: five kinds, five colours: {slots:?}");
        for state in ["bad", "warn", "good", "danger"] {
            assert!(!slots.contains(&tokens[state].to_ascii_lowercase()), "{theme}: a kind is drawn in the colour of --{state}");
        }
    }
}

/// The form names as many machines as an epoch has members beside this
/// instance, and no more: the page's bound is the contract's.
#[test]
fn the_form_takes_as_many_members_as_an_epoch_has() {
    assert_eq!(embra_tools_core::swarm_page::FORM_MEMBERS_MAX, embra_boot::swarm::MAX_MEMBERS);
    assert_eq!(embra_tools_core::swarm::MEMBERS_MAX % embra_boot::swarm::MAX_MEMBERS, 0, "the feed's room for members holds an epoch's");
}

/// The pairing code is read from another machine's screen: it is the
/// largest text of the page, in the code font, and spelled out for a
/// reader of the screen.
#[test]
fn the_pairing_code_is_the_pages_largest_text_and_is_spelled_for_a_reader() {
    let sizes = crate::theme_contract::size_tokens();
    let code = rule(".sw-code");
    let token = declared(&code, "font-size").and_then(|size| size.strip_prefix("var(").and_then(|name| name.strip_suffix(')')).map(str::to_string)).expect("a size token");
    let px = sizes[&token];
    assert!(sizes.values().all(|other| *other <= px), "{token} ({px}px) is the largest size of the page");
    assert_eq!(declared(&code, "font-family").as_deref(), Some("var(--font-code)"));
    let views = sources().into_iter().find(|(name, _)| name == "swarm/forming.rs").unwrap().1;
    assert!(views.contains("<span class=\"sw-code\" aria-label=spelled(&row.code)>{row.code.clone()}</span>"));
}

/// The views the display console shows of the conversation (the swarm
/// page's pane: the timeline's bubbles, a wizard's prompt, the composer)
/// and every view of the swarm page draw no emoji outside an element of
/// the class the display hides: its fonts have none, and one drawn there
/// is an empty box. A sign that carries meaning has a word beside it.
#[test]
fn the_views_the_display_shows_wrap_every_emoji() {
    fn emoji(c: char) -> bool {
        matches!(u32::from(c), 0x1F000..=0x1FAFF | 0x2600..=0x27BF | 0x2B00..=0x2BFF | 0xFE0F)
    }
    let chat = std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("../embra-web-ui/src/chat.rs")).expect("the chat views");
    // The file's functions, each from its own line to the next one's.
    let mut functions: Vec<(String, Vec<&str>)> = Vec::new();
    for line in chat.lines() {
        let head = line.strip_prefix("pub fn ").or_else(|| line.strip_prefix("fn ")).or_else(|| line.strip_prefix("async fn "));
        if let Some(head) = head {
            let name: String = head.chars().take_while(|c| c.is_alphanumeric() || *c == '_').collect();
            functions.push((name, Vec::new()));
        }
        if let Some((_, lines)) = functions.last_mut() {
            lines.push(line);
        }
    }
    let mut read = 0;
    let mut bare = Vec::new();
    for shown in ["ChatPane", "PaneBody", "ChatScroll", "BubbleView", "SetupOverlay", "ChatInput"] {
        let (_, lines) = functions.iter().find(|(name, _)| name == shown).unwrap_or_else(|| panic!("the view {shown}"));
        for line in lines.iter().filter(|line| !line.trim_start().starts_with("//")) {
            if line.chars().any(emoji) {
                read += 1;
                if !line.contains("emoji\"") {
                    bare.push(format!("{shown}: {}", line.trim()));
                }
            }
        }
    }
    assert!(read >= 6, "the emoji of the pane's views were read: {read}");
    for (name, source) in sources() {
        for line in code(&source).lines().filter(|line| line.chars().any(emoji)) {
            bare.push(format!("{name}: {}", line.trim()));
        }
    }
    assert!(bare.is_empty(), "an emoji outside an element of the class `emoji`:\n{}", bare.join("\n"));
    // And the display hides that class.
    assert!(crate::theme_contract::CSS.contains("body.kiosk .emoji { display: none; }"));
}
