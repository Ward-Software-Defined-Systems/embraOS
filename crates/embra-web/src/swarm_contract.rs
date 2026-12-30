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
//! and so over the page's. These tests live in this crate because the
//! workspace's suite runs its tests: the page's crate is outside the
//! workspace, and its own tests run in a job of their own (CI's `frontend`).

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
    // The link back names the console's path, and each link is built from this machine's own host and the two doors' ports:
    // the page's own first, the other door's second (`other_door_port` says where the browser reaches it).
    assert!(page.contains(&format!("other_door(status.swarm_page.as_ref()?.port, status.console_page.as_ref()?.port, \"{}\")", embra_boot::web::CONSOLE_PATH)), "the console's path is the contract's");
    assert!(page.contains("other_door(status.console_page.as_ref()?.port, door.port, PATH)"), "and the console's page links the swarm page from its own door");
    assert_eq!(crate::assets::Door::Swarm.page().path(), embra_boot::web::SWARM_PATH);
    assert_eq!(embra_boot::web::swarm_urls("t", &[], None)[0].url, format!("https://localhost:{}{}?token=t", embra_boot::web::SWARM_PORT, embra_boot::web::SWARM_PATH));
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
    // That link's URL is this machine's host and a port made of the status answer's two and this page's own
    // (`other_door_port`, numbers alone), and nothing else is made into one.
    let page = sources().into_iter().find(|(name, _)| name == "swarm/mod.rs").unwrap().1;
    assert!(page.contains("let host = location.hostname().ok()?;"));
    assert!(page.contains("let port = embra_tools_core::swarm_page::other_door_port(here, there, &location.port().ok()?)?;"));
    assert!(page.contains("Some(format!(\"https://{host}:{port}{path}\"))"));
    assert_eq!(code(&page).matches("other_door(").count(), 3, "its definition, the console's page and the swarm page's own");
}

/// Whatever can be clicked on the picture has a focusable twin: a node's
/// click gives its member's card the focus, and goes nowhere. The handler
/// is on the picture's box (the canvas stays as it is pinned), it finds the
/// member with the scene's own placement in the picture's space, and the
/// card has the id it looks for, a focus it can be given and a ring of its
/// own: a focus a script gives after a click is no `:focus-visible`.
#[test]
fn a_click_on_the_picture_focuses_a_members_card_and_goes_nowhere() {
    let stage = stage();
    assert!(stage.contains("<div class=\"sw-stage\" on:click=on_click>"));
    assert!(stage.contains("let s = Letters::from_page().scale;"));
    assert!(stage.contains("node_at(&nodes_of(&feed.state), w, h, x, y)"));
    let handler = &stage[stage.find("let on_click = ").expect("the handler")..stage.find("view! {").expect("the view")];
    assert!(handler.contains("focus_card(n);"));
    for going in ["location", "navigate", "href", "open(", "history"] {
        assert!(!handler.contains(going), "the click goes nowhere: {going}");
    }
    let focus = &stage[stage.find("fn focus_card(").expect("the focus")..];
    assert!(focus.contains("document.get_element_by_id(&super::card_id(n))") && focus.contains("card.focus()"));
    let epoch = sources().into_iter().find(|(name, _)| name == "swarm/epoch.rs").expect("the epoch's view").1;
    assert!(code(&epoch).contains("<li class=\"sw-card sw-member\" id=super::card_id(member.n) tabindex=\"-1\""));
    let page = sources().into_iter().find(|(name, _)| name == "swarm/mod.rs").expect("the page").1;
    assert!(code(&page).contains("format!(\"sw-member-{n}\")"));
    assert!(crate::theme_contract::CSS.contains(".sw-member:focus { outline: 2px solid var(--focus); outline-offset: 2px; }"));
}

/// The Wire, Tasks and Frame tabs draw newest first, through the page
/// model's two functions (`swarm_page::newest_first`,
/// `swarm_page::frame_newest_first`), which its tests hold to the order;
/// what a tab does not draw is counted under its list; and the built-in
/// kinds of message, which every epoch has from its start, come after the
/// frame's own.
#[test]
fn the_wire_the_tasks_and_the_frame_are_listed_newest_first() {
    let epoch = code(&sources().into_iter().find(|(name, _)| name == "swarm/epoch.rs").expect("the epoch's view").1);
    assert!(epoch.contains("let (rows, hidden) = newest_first(rows, WIRE_SHOWN, dropped);"), "the wire");
    assert!(epoch.contains("let (list, hidden) = newest_first(list, usize::MAX, dropped);"), "the tasks");
    assert!(epoch.contains("Tab::Frame => frame_view(&frame_newest_first(&frame.get()), &members.get())"), "the frame");
    for (list, count) in [("<ol class=\"sw-list sw-wire\">{rows.into_iter()", "earlier entries are not shown here"), ("<ul class=\"sw-list\">{list.into_iter()", "earlier tasks are not listed")] {
        let (at_list, at_count) = (epoch.find(list).unwrap_or_else(|| panic!("{list}")), epoch.find(count).unwrap_or_else(|| panic!("{count}")));
        assert!(at_list < at_count, "the count of what is not drawn is under the list: {count}");
    }
    let from = epoch.find("fn frame_view(").expect("the frame's view");
    let frame = &epoch[from..from + epoch[from..].find("\n}\n").expect("its end")];
    let (own, built_in) = (frame.find("frame.kinds.iter()").expect("the frame's kinds"), frame.find("BUILT_IN_KINDS.iter()").expect("the built-in kinds"));
    assert!(own < built_in, "the built-in kinds come after the frame's own");
}

/// The page says what the service says of a lost epoch, of one taken
/// back, and of a member whose certificate is not good by this machine's
/// clock, in the words the page's model holds (`swarm_page`).
#[test]
fn the_page_says_a_lost_epoch_one_taken_back_and_a_certificates_dates() {
    let source = |name: &str| code(&sources().into_iter().find(|(file, _)| file == name).unwrap_or_else(|| panic!("{name}")).1);
    let open = source("swarm/open.rs");
    assert!(open.contains("(!this.lost.is_empty()).then(|| embra_tools_core::swarm_page::lost_word(&this.lost))"));
    let epoch = source("swarm/epoch.rs");
    assert!(epoch.contains("epoch.taken_from.map(|from| (from, epoch.reading_log))") && epoch.contains("taken_back_word(&name_of(members, from), reading)"));
    assert!(epoch.contains("{member.dates_refused.then(|| view! { <p class=\"sw-bad\">{DATES_REFUSED}</p> })}"));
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
/// page's pane: the timeline's bubbles, a wizard's prompt, the composer),
/// the desktop page's own (`app.rs`: the sidebar with its forms, the
/// banners) and every view of the swarm page draw no emoji outside an
/// element of the class the display hides: its fonts have none, and one drawn there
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
    let desktop = std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("../embra-web-ui/src/app.rs")).expect("the desktop page");
    let views = desktop.split("#[cfg(test)]").next().unwrap_or_default();
    for line in views.lines().filter(|line| !line.trim_start().starts_with("//") && line.chars().any(emoji) && !line.contains("emoji\"")) {
        bare.push(format!("app.rs: {}", line.trim()));
    }
    for (name, source) in sources() {
        for line in code(&source).lines().filter(|line| line.chars().any(emoji)) {
            bare.push(format!("{name}: {}", line.trim()));
        }
    }
    assert!(bare.is_empty(), "an emoji outside an element of the class `emoji`:\n{}", bare.join("\n"));
    // And the display hides that class.
    assert!(crate::theme_contract::CSS.contains("body.kiosk .emoji { display: none; }"));
}

/// The picture's source, without its comments and its tests.
fn stage() -> String {
    let source = sources().into_iter().find(|(name, _)| name == "swarm/stage.rs").expect("the picture's file").1;
    let source = &source[..source.find("#[cfg(test)]").expect("its tests")];
    code(source)
}

/// The words of the picture are drawn on a canvas, where no rule of the
/// stylesheet reaches them and the theme's contract reads nothing. They
/// are all drawn by one function: in the page's family, at a size that
/// is one of four constants of twelve pixels or more, in the theme's
/// text colour or its dim one, whole. On the canvas's own ground that is
/// a pair the theme's contract already holds in every theme.
#[test]
fn the_swarm_scenes_words_keep_their_size_and_their_contrast() {
    let stage = stage();
    assert_eq!(stage.matches("fill_text(").count(), 1, "one function draws every word");
    assert_eq!(stage.matches("stroke_text(").count(), 0);
    let ink = &stage[stage.find("fn ink_text(").expect("the function that draws a word")..];
    let ink = &ink[..ink.find("\n}\n").expect("its end")];
    assert!(ink.contains("fill_text(") && ink.contains("ctx.set_fill_style_str(&paint(colour, 1.0));"), "a word is drawn whole: {ink}");
    for (name, _) in sources().into_iter().filter(|(name, _)| name != "swarm/stage.rs") {
        let other = sources().into_iter().find(|(n, _)| *n == name).unwrap().1;
        assert!(!code(&other).contains("fill_text(") && !code(&other).contains("get_context("), "{name} draws on a canvas");
    }
    let mut drawn = 0;
    for line in stage.lines().filter(|line| line.contains("ink_text(") && !line.contains("fn ink_text(")) {
        drawn += 1;
        assert!(["NAME_PX", "STATE_PX", "PLATE_PX", "COUNT_PX"].iter().any(|size| line.contains(&format!(", {size}, "))), "a word's size is one of the four: {}", line.trim());
        assert!(line.contains(", ink.txt, ") || line.contains(", ink.txt_dim, "), "a word is drawn in the theme's text colour: {}", line.trim());
    }
    assert!(drawn >= 4, "the words of the picture were read: {drawn}");
    for size in ["NAME_PX", "STATE_PX", "PLATE_PX", "COUNT_PX"] {
        let at = stage.find(&format!("const {size}: f64 = ")).unwrap_or_else(|| panic!("{size}"));
        let value = &stage[at + size.len() + 14..];
        let px: f64 = value[..value.find(';').unwrap()].parse().unwrap_or_else(|_| panic!("{size} is a number"));
        assert!(px >= 12.0, "{size} draws a word at {px} pixels");
    }
    // The ground the words stand on is the theme's, painted whole at every frame, and a plate under a word is that ground too.
    assert!(stage.contains("ctx.set_fill_style_str(&paint(ink.bg, 1.0));\n    ctx.fill_rect(0.0, 0.0, w, h);"));
    // The picture is said in words for a reader who does not see it.
    assert!(stage.contains("<canvas node_ref=canvas_ref class=\"sw-canvas\" role=\"img\" aria-label=move || said.get()></canvas>"));
    assert!(stage.contains("let words = st.scene.describe();"));
}

#[test]
fn the_swarm_scene_draws_with_the_pages_family() {
    let stage = stage();
    let fonts: Vec<&str> = stage.lines().filter(|line| line.contains("set_font(")).collect();
    assert_eq!(fonts.len(), 1, "{fonts:?}");
    assert!(fonts[0].contains("letters.family"), "{}", fonts[0]);
    assert!(stage.contains("crate::theme::token(\"--font-ui\")") && stage.contains("crate::theme::token(\"--font-scale\")"));
    // The sizes follow the page's scale: the picture is drawn in a space that many times smaller.
    assert!(stage.contains("ctx.set_transform(ratio * s, 0.0, 0.0, ratio * s, 0.0, 0.0);"));
}

/// Every colour of the picture is a token of the theme, read from the
/// page: the picture follows the theme, and a theme cannot replace a
/// colour that is written in the source. One function writes a colour
/// for the canvas, of three channels it was handed.
#[test]
fn the_swarm_scene_names_no_colour_of_its_own() {
    let stage = stage();
    assert_eq!(stage.matches("rgba(").count(), 1, "one function writes a colour for the canvas");
    let paint = &stage[stage.find("fn paint(").expect("that function")..];
    assert!(paint[..paint.find("\n}\n").unwrap()].contains("format!(\"rgba({r},{g},{b},{:.3})\""));
    for written in ["rgb(", "hsl(", "hsla(", "\"#", "\"white\"", "\"black\"", "\"red\"", "\"transparent\""] {
        assert!(!stage.contains(written), "the picture's source writes {written}");
    }
    // Each token it reads is one every theme defines.
    let themes = blocks();
    let mut read = Vec::new();
    for part in stage.split("read(\"--").skip(1) {
        read.push(part[..part.find('"').unwrap()].to_string());
    }
    assert!(read.len() >= 10, "the tokens the picture reads: {read:?}");
    for token in read.iter().map(String::as_str).chain(KIND_SLOTS.iter().chain([&KIND_UNDECLARED]).map(|token| token.trim_start_matches("--"))) {
        for (theme, tokens) in &themes {
            assert!(tokens.contains_key(token), "{theme} defines no --{token}");
        }
    }
    assert!(stage.contains("kinds: [read(KIND_SLOTS[0])?, read(KIND_SLOTS[1])?, read(KIND_SLOTS[2])?, read(KIND_SLOTS[3])?, read(KIND_SLOTS[4])?],"));
    // No colour stands in for a token that does not read: nothing is drawn until every one does.
    assert!(stage.contains("let Some(ink) = stage.ink.as_ref() else { return };"));
}

/// The display console draws in software, the whole screen for every
/// frame. The picture asks it for nothing that costs it most (a blur, a
/// gradient, a dashed stroke, a fade over the canvas), draws there from a
/// timer at the activity strip's pace and not at every frame of the
/// screen, draws no frame for a picture that stands still, and keeps at
/// most a bounded number of pixels behind the canvas.
#[test]
fn the_swarm_scene_asks_nothing_costly_of_the_display() {
    let stage = stage();
    for costly in ["shadow_blur", "set_shadow", "set_line_dash", "create_linear_gradient", "create_radial_gradient", "create_pattern", "set_global_alpha", "set_filter", "set_global_composite_operation"] {
        assert!(!stage.contains(costly), "the picture uses {costly}");
    }
    let strip = crate::theme_contract::STRIP;
    let pace = |source: &str, name: &str| -> i32 {
        let at = source.find(&format!("const {name}: i32 = ")).unwrap_or_else(|| panic!("{name}"));
        let value = &source[at + name.len() + 14..];
        value[..value.find(';').unwrap()].parse().unwrap_or_else(|_| panic!("{name} is a number"))
    };
    assert_eq!(pace(&stage, "DISPLAY_FRAME_MS_MOVING"), pace(strip, "KIOSK_FRAME_MS_BUSY"), "the strip's pace while something moves");
    assert_eq!(pace(&stage, "QUIET_FRAME_MS"), pace(strip, "KIOSK_FRAME_MS_IDLE"), "the strip's pace while nothing does");
    assert!(stage.contains("Fidelity::Stepped => {") && stage.contains("again.set_timeout_with_callback_and_timeout_and_arguments_0(cb, wait)"), "the display's frames come from a timer");
    assert!(stage.contains("let wanted = !stage.borrow().hidden && (moving || stage.borrow().dirty);"), "a picture that stands still is not drawn again");
    assert!(stage.contains("let ratio = dpr.min((BACKING_PIXELS_MAX / (w * h)).sqrt()).max(0.5);") && stage.contains("const BACKING_PIXELS_MAX: f64 = 1_500_000.0;"));
    // A reader who asked for less motion gets a picture that does not move, and a hidden page plays nothing back.
    assert!(stage.contains("let fidelity = if less_motion() {\n        Fidelity::Still"));
    assert!(stage.contains("if st.hidden && !hidden {\n                st.scene.settle();"));
    // The frames end with the view that holds the canvas.
    assert!(stage.contains("if gone.load(Ordering::SeqCst) {") && stage.contains("on_cleanup(move || gone.store(true, Ordering::SeqCst));"));
}
