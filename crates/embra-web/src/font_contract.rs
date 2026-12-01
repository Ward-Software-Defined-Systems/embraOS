//! The fonts of the web console, held to their list (`embra_tools_core::font`)
//! and to their source (`scripts/fonts.sources`): every face of every
//! bundled typeface is a file under `embra-web-ui/assets/fonts/`, a TrueType
//! file (the display console's WPE is built without WOFF2), byte for byte
//! the file of the source's commit, and each family's licence is beside it.

//!
//! And the stylesheet to the list: a block for every font in the list's
//! order, the default the look the page always had, an `@font-face` for
//! every face and no other, every family named through a token, every size
//! a token of the page's scale, the terminal's size the list's default. And
//! the terminal's box to the screen, whatever the size.

use crate::theme_contract::{rules, size_tokens, CSS, STRIP, TERMINAL_PAGE};
use embra_tools_core::font::{Style, DEFAULT_SIZE, FONTS, TYPEFACES};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

/// The stacks of the default, `system`: the families the page named before
/// it bundled any.
const TODAY_UI: &str = "'Inter', system-ui, -apple-system, sans-serif";
const TODAY_CODE: &str = "ui-monospace, SFMono-Regular, Menlo, Consolas, monospace";
/// The terminal's, as the page script always wrote it: the script's own
/// default, for a font whose faces are not in yet, is the same string.
const TODAY_TERM: &str = "'JetBrains Mono','Fira Code',ui-monospace,monospace";

/// A rule's custom property, by name.
fn token<'a>(declarations: &'a str, name: &str) -> Option<&'a str> {
    declarations.split(';').find_map(|d| d.trim().strip_prefix(name).and_then(|v| v.trim().strip_prefix(':')).map(str::trim))
}

/// The `@font-face` rules: each one's declarations.
fn font_faces() -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = CSS;
    while let Some(at) = rest.find("@font-face {") {
        let body = &rest[at + "@font-face {".len()..];
        let end = body.find('}').expect("a face's end");
        out.push(body[..end].trim().to_string());
        rest = &body[end..];
    }
    out
}

fn fonts_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../embra-web-ui/assets/fonts")
}

/// The list's lines: the sha256 and the place of each file.
fn sources() -> Vec<(String, String)> {
    let list = std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/fonts.sources")).expect("scripts/fonts.sources");
    list.lines()
        .filter(|l| !l.is_empty() && !l.starts_with('#') && !l.starts_with("commit "))
        .map(|l| {
            let mut words = l.split_whitespace();
            (words.next().unwrap().to_string(), words.next().unwrap().to_string())
        })
        .collect()
}

#[test]
fn every_bundled_face_is_its_sources_truetype_file_with_its_licence_beside_it() {
    let dir = fonts_dir();
    let listed = sources();
    let mut expected: Vec<String> = Vec::new();
    for t in TYPEFACES {
        for face in t.faces {
            let path = dir.join(t.dir).join(face.file);
            let bytes = std::fs::read(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
            assert!(
                bytes.starts_with(&[0, 1, 0, 0]) || bytes.starts_with(b"true"),
                "{}/{} is a TrueType file (the display console reads no WOFF2)",
                t.dir,
                face.file
            );
            expected.push(format!("{}/{}", t.dir, face.file));
        }
        let licence = std::fs::read_to_string(dir.join(t.dir).join("OFL.txt")).unwrap_or_else(|e| panic!("{}/OFL.txt: {e}", t.dir));
        assert!(licence.contains("SIL OPEN FONT LICENSE Version 1.1"), "{}: the licence is the OFL 1.1", t.dir);
        expected.push(format!("{}/OFL.txt", t.dir));
    }
    expected.sort();
    let mut places: Vec<String> = listed.iter().map(|(_, p)| p.clone()).collect();
    places.sort();
    assert_eq!(places, expected, "the source list names every bundled file and no other");
    let on_disk: Vec<String> = {
        let mut v = Vec::new();
        for family in std::fs::read_dir(&dir).unwrap() {
            let family = family.unwrap();
            for file in std::fs::read_dir(family.path()).unwrap() {
                v.push(format!("{}/{}", family.file_name().to_string_lossy(), file.unwrap().file_name().to_string_lossy()));
            }
        }
        v.sort();
        v
    };
    assert_eq!(on_disk, expected, "assets/fonts holds the bundled files and nothing else");
    for (digest, place) in &listed {
        let got = format!("{:x}", Sha256::digest(std::fs::read(dir.join(place)).unwrap()));
        assert_eq!(&got, digest, "{place} is the file of the source's commit");
    }
}

#[test]
fn the_stylesheet_has_a_block_for_every_font_in_the_lists_order_and_no_other() {
    let blocks: Vec<(String, String)> = rules()
        .into_iter()
        .filter(|(at, selector, _)| at.is_empty() && selector.contains("[data-font="))
        .map(|(_, selector, declarations)| (selector, declarations))
        .collect();
    let names: Vec<String> = blocks
        .iter()
        .map(|(selector, _)| selector.split("[data-font=\"").nth(1).and_then(|r| r.split('"').next()).unwrap().to_string())
        .collect();
    let list: Vec<&str> = FONTS.iter().map(|f| f.name).collect();
    assert_eq!(names, list, "a block a font, in the list's order");
    assert_eq!(blocks[0].0, ":root, [data-font=\"system\"]", "the default is also the root's");
    for ((_, declarations), font) in blocks.iter().zip(FONTS) {
        let ui = token(declarations, "--font-ui").unwrap_or_else(|| panic!("{}: --font-ui", font.name));
        let code = token(declarations, "--font-code").unwrap_or_else(|| panic!("{}: --font-code", font.name));
        let term = token(declarations, "--font-term").unwrap_or_else(|| panic!("{}: --font-term", font.name));
        match (font.sans, font.mono) {
            (Some(sans), Some(mono)) => {
                assert!(ui.starts_with(&format!("'{}', ", sans.family)), "{}: {ui}", font.name);
                assert!(code.starts_with(&format!("'{}', ", mono.family)), "{}: {code}", font.name);
                assert!(term.starts_with(&format!("'{}', ", mono.family)), "{}: {term}", font.name);
            }
            _ => {
                assert_eq!((ui, code, term), (TODAY_UI, TODAY_CODE, TODAY_TERM), "the default is the look the page always had");
            }
        }
    }
}

#[test]
fn the_default_names_no_family_the_page_bundles() {
    for t in TYPEFACES {
        for today in [TODAY_UI, TODAY_CODE, TODAY_TERM] {
            assert!(!today.contains(t.family), "{} in the default's stack", t.family);
        }
        // A face rule names the bundled family by its own name, never one
        // the default's stacks name: declaring 'Inter' would change the default.
        assert!(!["'Inter'", "'JetBrains Mono'", "'Fira Code'"].iter().any(|n| n.trim_matches('\'') == t.family), "{}", t.family);
    }
}

#[test]
fn every_bundled_face_has_its_face_rule_and_no_other_face_rule_is_there() {
    let faces = font_faces();
    let mut expected = Vec::new();
    for t in TYPEFACES {
        for face in t.faces {
            let weight = if face.weight.0 == face.weight.1 { face.weight.0.to_string() } else { format!("{} {}", face.weight.0, face.weight.1) };
            let style = if face.style == Style::Italic { "italic" } else { "normal" };
            expected.push(format!(
                "font-family: '{}'; src: url('/assets/fonts/{}/{}') format('truetype'); font-weight: {weight}; font-style: {style}; font-display: swap;",
                t.family, t.dir, face.file
            ));
        }
    }
    assert_eq!(faces, expected, "an @font-face a face, in the list's order, and no other");
}

#[test]
fn no_rule_names_a_font_family_but_through_the_tokens() {
    for (_, selector, declarations) in rules() {
        for declaration in declarations.split(';') {
            let d = declaration.trim();
            if let Some(v) = d.strip_prefix("font-family:") {
                assert!(matches!(v.trim(), "var(--font-ui)" | "var(--font-code)" | "var(--font-term)"), "`{selector}` names a family: {d}");
            }
            if let Some(v) = d.strip_prefix("font:") {
                let v = v.trim();
                assert!(v == "inherit" || v.ends_with("var(--font-ui)") || v.ends_with("var(--font-code)") || v.ends_with("var(--font-term)"), "`{selector}` names a family: {d}");
            }
        }
    }
    // The terminal takes its family from the page, and the strip draws with the page's.
    assert!(TERMINAL_PAGE.contains("embraToken(\"--font-term\")"), "the terminal reads --font-term");
    assert!(
        TERMINAL_PAGE.contains("fontFamily: termFamilyReady ? termFamily : TERM_FAMILY_DEFAULT,"),
        "the terminal is built with the page's family, or the default's while the page's is not in"
    );
    assert!(
        TERMINAL_PAGE.contains(&format!("const TERM_FAMILY_DEFAULT = \"{TODAY_TERM}\";")),
        "the script's default is the stylesheet's"
    );
    for line in STRIP.lines().filter(|l| l.contains("set_font(")) {
        assert!(line.contains("v.lettering.family"), "the strip draws with the page's family: {}", line.trim());
    }
}

#[test]
fn every_text_size_is_a_token_of_the_pages_scale_and_the_terminals_is_the_lists_default() {
    let tokens = size_tokens();
    for (_, selector, declarations) in rules() {
        for declaration in declarations.split(';') {
            if let Some(v) = declaration.trim().strip_prefix("font-size:") {
                let name = v.trim().strip_prefix("var(").and_then(|n| n.strip_suffix(')'));
                assert!(name.is_some_and(|n| tokens.contains_key(n)), "`{selector}` sets a size outside the tokens: {v}");
            }
        }
    }
    let sizes = rules().into_iter().find(|(at, s, _)| at.is_empty() && s == ":root").expect("the block of sizes").2;
    assert_eq!(token(&sizes, "--font-scale"), Some("1"), "the page's own sizes at the default");
    assert_eq!(token(&sizes, "--term-fs"), Some(format!("{DEFAULT_SIZE}px").as_str()), "the terminal's default is the list's");
}

/// The value a rule gives a property: its last declaration of it.
fn declared<'a>(declarations: &'a str, property: &str) -> Option<&'a str> {
    declarations.split(';').rev().find_map(|d| d.split_once(':').filter(|(p, _)| p.trim() == property).map(|(_, v)| v.trim()))
}

/// The terminal's box is the screen's at every size, and never grows with
/// what it holds. The fit gives the terminal as many rows and columns as
/// its box holds (`addon-fit.js`, `proposeDimensions`: the computed size of
/// `#embra-term`), which is all of `.term-wrap`, the flex item that takes
/// what `.main` leaves, and `.main` is the shell's `1fr` row and column. A
/// `1fr` track and a flex item are never smaller than what they hold unless
/// they say `min-height: 0` (`min-width: 0` across). Without it a terminal
/// larger than its box (a size raised while the page stands, until the fit
/// has run) grows the row, the page scrolls, and the fit, measuring a box
/// that grew around the terminal, keeps the rows it had. A page loaded
/// again fitted, since xterm starts at 24 rows.
#[test]
fn the_terminals_box_is_the_screens_and_never_grows_with_what_it_holds() {
    let rules = rules();
    let rule = |selector: &str| {
        rules
            .iter()
            .find(|(at, s, _)| at.is_empty() && s == selector)
            .map(|(_, _, declarations)| declarations.as_str())
            .unwrap_or_else(|| panic!("a rule for `{selector}`"))
    };
    for (selector, property, value) in [
        (".main", "min-height", "0"),
        (".main", "min-width", "0"),
        (".term-wrap", "flex", "1"),
        (".term-wrap", "min-height", "0"),
        ("#embra-term", "height", "100%"),
        ("#embra-term", "width", "100%"),
    ] {
        assert_eq!(declared(rule(selector), property), Some(value), "`{selector}` says `{property}: {value}`, or the terminal's box grows with the terminal");
    }
}
