//! The web UI's views read as they are written.
//!
//! Leptos's `view!` (rstml) ends an opening tag at its first `>`. An
//! attribute's value that holds one outside braces (a comparison's `>` or
//! `>=`, a closure's `->`, a type's `>`) is cut there: the attribute keeps
//! what came before it, and the rest of the tag becomes the element's text.
//! Nothing fails to build. The font picker's + button was cut at `>=`: its
//! `disabled` took the size itself, present always, its click handler was
//! text, and the button showed that text. A value with a `>` is written in
//! braces: `disabled={move || size.get() >= SIZE_MAX}`.
//!
//! A cut always leaves text outside quotes, and no view of the UI holds any
//! otherwise. The check reads every `view!` in the UI's source as rstml
//! splits it, a tag from its `<` to its first `>`, and finds nothing between
//! the tags but quoted text and blocks.

use proc_macro2::{Delimiter, TokenStream, TokenTree};
use std::path::{Path, PathBuf};

fn ui_source() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../embra-web-ui/src")
}

/// The UI's Rust files.
fn sources() -> Vec<PathBuf> {
    fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
        for entry in std::fs::read_dir(dir).unwrap_or_else(|e| panic!("{}: {e}", dir.display())) {
            let path = entry.expect("a directory entry").path();
            if path.is_dir() {
                walk(&path, out);
            } else if path.extension().is_some_and(|x| x == "rs") {
                out.push(path);
            }
        }
    }
    let mut out = Vec::new();
    walk(&ui_source(), &mut out);
    out.sort();
    out
}

fn is(token: &TokenTree, c: char) -> bool {
    matches!(token, TokenTree::Punct(p) if p.as_char() == c)
}

/// The body of every `view!` in `stream`, the ones inside another's blocks
/// too.
fn views(stream: TokenStream, out: &mut Vec<Vec<TokenTree>>) {
    let tokens: Vec<TokenTree> = stream.into_iter().collect();
    for (i, token) in tokens.iter().enumerate() {
        let TokenTree::Group(group) = token else { continue };
        if i >= 2 && is(&tokens[i - 1], '!') && matches!(&tokens[i - 2], TokenTree::Ident(name) if name == "view") {
            out.push(group.stream().into_iter().collect());
        }
        views(group.stream(), out);
    }
}

/// Text in quotes, or a block.
fn quoted_or_block(token: &TokenTree) -> bool {
    match token {
        TokenTree::Literal(literal) => {
            let literal = literal.to_string();
            literal.starts_with('"') || literal.starts_with("r\"") || literal.starts_with("r#")
        }
        TokenTree::Group(group) => group.delimiter() == Delimiter::Brace,
        _ => false,
    }
}

/// What a view's body holds outside its tags, its quoted text and its
/// blocks, each run said as its tokens. A tag runs from its `<` to its first
/// `>`, as rstml reads it; a group is one token, so a `>` inside braces ends
/// nothing.
fn unquoted(view: &[TokenTree]) -> Vec<String> {
    let mut found = Vec::new();
    let mut i = 0;
    while i < view.len() {
        if is(&view[i], '<') {
            match view[i + 1..].iter().position(|t| is(t, '>')) {
                Some(n) => i += n + 2,
                None => {
                    found.push("a tag that never ends".to_string());
                    break;
                }
            }
        } else if quoted_or_block(&view[i]) {
            i += 1;
        } else {
            let start = i;
            while i < view.len() && !is(&view[i], '<') && !quoted_or_block(&view[i]) {
                i += 1;
            }
            found.push(view[start..i].iter().map(ToString::to_string).collect::<Vec<_>>().join(" "));
        }
    }
    found
}

fn tokens(source: &str) -> Vec<TokenTree> {
    source.parse::<TokenStream>().expect("tokens").into_iter().collect()
}

#[test]
fn a_value_cut_at_a_greater_than_sign_is_found_and_the_same_value_in_braces_is_not() {
    // The font picker's + button as it was, and as it is.
    let cut = tokens(r#"<button class="btn" disabled=move || size.get() >= SIZE_MAX on:click=move |_| step(1)>"+"</button>"#);
    assert_eq!(unquoted(&cut), ["= SIZE_MAX on : click = move | _ | step (1) >"]);
    let braced = tokens(r#"<button class="btn" disabled={move || size.get() >= SIZE_MAX} on:click=move |_| step(1)>"+"</button>"#);
    assert_eq!(unquoted(&braced), Vec::<String>::new());
    // A `<` ends no tag, and a closure's arrow and a type's `>` cut as a
    // comparison does.
    assert_eq!(unquoted(&tokens(r#"<b hidden=move || n.get() <= 1>"x"</b>"#)), Vec::<String>::new());
    assert_eq!(unquoted(&tokens(r#"<b title=move || -> String { t() }>"x"</b>"#)), ["String", ">"]);
    assert_eq!(unquoted(&tokens(r#"<Show when=move || n.get() > 0><b/></Show>"#)), ["0 >"]);
    assert_eq!(unquoted(&tokens(r#"<b node_ref=NodeRef::<Div>::new()>"x"</b>"#)), [": : new () >"]);
}

#[test]
fn no_attribute_in_a_view_is_cut_short_at_a_greater_than_sign() {
    let mut read = Vec::new();
    let mut cut = Vec::new();
    for file in sources() {
        let source = std::fs::read_to_string(&file).unwrap_or_else(|e| panic!("{}: {e}", file.display()));
        let stream: TokenStream = source.parse().unwrap_or_else(|e| panic!("{}: {e:?}", file.display()));
        let name = file.strip_prefix(ui_source()).expect("under src").display().to_string();
        let mut bodies = Vec::new();
        views(stream, &mut bodies);
        if !bodies.is_empty() {
            read.push(name.clone());
        }
        for body in bodies {
            cut.extend(unquoted(&body).into_iter().map(|text| format!("{name}: {text}")));
        }
    }
    // The walk reaches the views it is for: the pickers', the desktop
    // page's, the phone's and the swarm page's.
    for file in ["font.rs", "theme.rs", "app.rs", "chat.rs", "swarm/mod.rs", "swarm/open.rs", "swarm/forming.rs", "swarm/epoch.rs"] {
        assert!(read.iter().any(|r| r == file), "no view read in {file}: {read:?}");
    }
    assert!(
        cut.is_empty(),
        "text outside quotes in a view: an attribute's value holds a `>` outside braces, and its tag ended there:\n{}",
        cut.join("\n")
    );
}
