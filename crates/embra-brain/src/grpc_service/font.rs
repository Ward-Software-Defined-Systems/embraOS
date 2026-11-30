//! `/font`: the font of the web console and the size of its text.
//!
//! The browser's page, the phone's page and the machine's own display are
//! one page, and one font at one size is in force for the whole machine
//! (`embra_tools_core::font`): one line in one small file on STATE. This
//! command and the web console's picker write that file; the web console
//! reads it for every page it serves and every status answer, so nothing
//! here tells it: an open page follows at its next poll.
//!
//! The command is answered before a session too (`update::SetupCommands`):
//! a font and a size can be chosen while the wizard or Learning Mode runs.

use std::path::Path;

use tokio::sync::mpsc;
use tonic::Status;

use embra_common::proto::brain::{conversation_response, ConversationResponse, SystemMessage, SystemMessageType};
use embra_tools_core::font::{self, Change, FONTS};

/// What follows a change, said with it.
const FOLLOW: &str = "Every open page of the web console and the display console follow within a few seconds, the terminal fitted to its new size. The serial console keeps its terminal's font.";

fn names() -> String {
    FONTS.iter().map(|f| f.name).collect::<Vec<_>>().join(", ")
}

/// How the size is set.
fn size_how() -> String {
    format!(
        "/font size <{}-{}> sets the terminal's text in pixels (the default is {}); above {} the page's text grows in the same proportion.",
        font::SIZE_MIN,
        font::SIZE_MAX,
        font::DEFAULT_SIZE,
        font::DEFAULT_SIZE
    )
}

/// The fonts, the one in use and the size.
fn listing(look: &font::Look) -> String {
    let width = FONTS.iter().map(|f| f.name.len()).max().unwrap_or(0);
    let mut out = format!("Font: {}, {} px.\n", look.font.name, look.size);
    for f in FONTS {
        let mut notes = vec![f.note.to_string()];
        if f.name == font::DEFAULT {
            notes.push("the default".to_string());
        }
        if f.name == look.font.name {
            notes.push("in use".to_string());
        }
        out.push_str(&format!("  {:width$}  {}\n", f.name, notes.join("; ")));
    }
    out.push_str(&format!(
        "/font <name> sets the font for the whole machine: the web console in every browser, the phone's page and the display console. A font is a pair: a monospace face for the terminal and code, and its sans-serif sibling for the page. {} /font reset goes back to {} at {} px. The web console's sidebar and the phone's command list open a picker that shows each font.",
        size_how(),
        font::DEFAULT,
        font::DEFAULT_SIZE
    ));
    out
}

/// What was typed, said back cut short and without control characters.
fn shown(typed: &str) -> String {
    typed.chars().filter(|c| !c.is_control()).take(40).collect()
}

/// What `/font` answers to `args`, with the machine's font and size kept in `file`.
pub(super) fn font_answer(args: &str, file: &Path) -> (String, SystemMessageType) {
    let args = args.trim();
    let (word, rest) = args.split_once(char::is_whitespace).map_or((args, ""), |(word, rest)| (word, rest.trim()));
    match (word, rest) {
        ("", _) => (listing(&font::read(file)), SystemMessageType::Info),
        ("reset", "") => match font::reset(file) {
            Ok(()) => (
                format!("Font back to the default, {} at {} px. {FOLLOW}", font::DEFAULT, font::DEFAULT_SIZE),
                SystemMessageType::Info,
            ),
            Err(e) => (format!("The font could not be reset ({e}); it stays as it is."), SystemMessageType::Error),
        },
        ("size", "") => (format!("Size: {} px. {}", font::read(file).size, size_how()), SystemMessageType::Info),
        ("size", typed) => match font::parse_size(typed) {
            Some(size) => match font::write(file, Change::Size(size)) {
                Ok(look) => (format!("Size set to {} px. {FOLLOW}", look.size), SystemMessageType::Info),
                Err(e) => (format!("The size could not be stored ({e}); it stays as it is."), SystemMessageType::Error),
            },
            None => {
                let bounds = font::size_bounds();
                let (first, after) = bounds.split_at(1);
                (format!("{}{after}; '{}' is not one.", first.to_uppercase(), shown(typed)), SystemMessageType::Error)
            }
        },
        _ => match font::find(args) {
            Some(found) => match font::write(file, Change::Font(found.name)) {
                Ok(look) => (format!("Font set to {}. {FOLLOW}", look.font.name), SystemMessageType::Info),
                Err(e) => (format!("The font could not be stored ({e}); it stays as it is."), SystemMessageType::Error),
            },
            None => (
                format!("No font is called '{}'. The fonts: {}. /font alone says what each is.", shown(args), names()),
                SystemMessageType::Error,
            ),
        },
    }
}

pub(super) async fn handle_font_command(args: &str, tx: &mpsc::Sender<Result<ConversationResponse, Status>>) {
    let (content, kind) = font_answer(args, Path::new(font::STATE_FILE));
    let _ = tx
        .send(Ok(ConversationResponse {
            response_type: Some(conversation_response::ResponseType::System(SystemMessage { content, msg_type: kind as i32 })),
        }))
        .await;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("embra-brain-font-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("a scratch directory");
        dir.join("font")
    }

    #[test]
    fn font_alone_lists_every_font_and_the_size_and_marks_the_default_and_the_one_in_use() {
        let file = scratch("listing");
        let (said, kind) = font_answer("", &file);
        assert_eq!(kind, SystemMessageType::Info);
        assert!(said.starts_with(&format!("Font: {}, {} px.\n", font::DEFAULT, font::DEFAULT_SIZE)), "{said}");
        for f in FONTS {
            assert!(said.contains(&format!("  {}", f.name)) && said.contains(f.note), "{}: {said}", f.name);
        }
        assert_eq!(said.matches("the default; in use").count(), 1, "{said}");
        assert!(
            said.contains("/font <name>") && said.contains("/font size <12-32>") && said.contains("/font reset") && said.contains("picker"),
            "{said}"
        );
        assert!(!file.exists(), "a listing writes nothing");

        font::write(&file, Change::Both("plex", 20)).unwrap();
        let (said, _) = font_answer("  ", &file);
        assert!(said.starts_with("Font: plex, 20 px.\n"), "{said}");
        assert!(said.contains(&format!("{}; in use", font::find("plex").unwrap().note)), "{said}");
        assert!(said.contains("; the default\n") && !said.contains("the default; in use"), "{said}");
    }

    #[test]
    fn a_name_sets_the_font_and_keeps_the_size_and_a_size_keeps_the_font() {
        let file = scratch("set");
        let (said, kind) = font_answer(" ATKINSON ", &file);
        assert_eq!((said.as_str(), kind), (format!("Font set to atkinson. {FOLLOW}").as_str(), SystemMessageType::Info));
        assert_eq!(font::read(&file), font::Look { font: font::find("atkinson").unwrap(), size: font::DEFAULT_SIZE });

        let (said, kind) = font_answer("size  24", &file);
        assert_eq!((said.as_str(), kind), (format!("Size set to 24 px. {FOLLOW}").as_str(), SystemMessageType::Info));
        let (said, _) = font_answer("source", &file);
        assert_eq!(said, format!("Font set to source. {FOLLOW}"));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "source 24\n");
    }

    #[test]
    fn size_alone_says_the_size_and_how_it_is_set() {
        let file = scratch("size");
        let (said, kind) = font_answer("size", &file);
        assert_eq!(kind, SystemMessageType::Info);
        assert_eq!(said, format!("Size: 15 px. {}", size_how()));
        assert!(said.contains("/font size <12-32>") && said.contains("(the default is 15); above 15 the page's text grows"), "{said}");
        assert!(!file.exists(), "saying the size writes nothing");
    }

    #[test]
    fn reset_goes_back_to_the_default_font_at_the_default_size() {
        let file = scratch("reset");
        font::write(&file, Change::Both("plex", 30)).unwrap();
        let (said, kind) = font_answer("reset", &file);
        assert_eq!(kind, SystemMessageType::Info);
        assert_eq!(said, format!("Font back to the default, system at 15 px. {FOLLOW}"));
        assert!(!file.exists());
        assert_eq!(font::read(&file), font::Look::default());
        assert_eq!(font_answer("reset", &file).1, SystemMessageType::Info, "a second reset finds nothing to do and is no error");
    }

    #[test]
    fn a_word_that_is_no_font_and_a_size_out_of_bounds_are_refused_and_change_nothing() {
        let file = scratch("refused");
        font::write(&file, Change::Both("plex", 18)).unwrap();
        for typed in ["comic", "plex 18", "../plex", "--help", "reset now", "SIZE 18"] {
            let (said, kind) = font_answer(typed, &file);
            assert_eq!(kind, SystemMessageType::Error, "{typed}");
            assert_eq!(said, format!("No font is called '{typed}'. The fonts: {}. /font alone says what each is.", names()));
        }
        for typed in ["11", "33", "18.5", "eighteen", "18 px", "-1", "70000"] {
            let (said, kind) = font_answer(&format!("size {typed}"), &file);
            assert_eq!(kind, SystemMessageType::Error, "{typed}");
            assert_eq!(said, format!("The size is a whole number of pixels from 12 to 32 (the default is 15); '{typed}' is not one."));
        }
        // What is said back is cut short and carries no control character.
        let (said, _) = font_answer(&format!("x\u{1b}[31m{}", "y".repeat(80)), &file);
        assert!(said.starts_with(&format!("No font is called 'x[31m{}'.", "y".repeat(35))), "{said}");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "plex 18\n");
    }

    #[test]
    fn a_font_that_cannot_be_stored_is_an_error_that_says_so() {
        let file = scratch("unwritable").parent().unwrap().join("no-such-directory").join("font");
        let (said, kind) = font_answer(font::DEFAULT, &file);
        assert_eq!(kind, SystemMessageType::Error);
        assert!(said.starts_with("The font could not be stored (") && said.ends_with("); it stays as it is."), "{said}");
        let (said, kind) = font_answer("size 20", &file);
        assert_eq!(kind, SystemMessageType::Error);
        assert!(said.starts_with("The size could not be stored (") && said.ends_with("); it stays as it is."), "{said}");
    }
}
