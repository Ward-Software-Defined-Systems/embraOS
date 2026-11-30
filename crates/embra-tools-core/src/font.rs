//! The fonts of the web console, and the size its text is drawn at.
//!
//! One font and one size are in force for the whole machine, as one theme
//! is ([`crate::theme`]): the browser's page, the phone's page and the
//! machine's own display are one page. Both are kept in one small file on
//! STATE ([`STATE_FILE`], one line `<name> <size>`), which two doors write:
//! the brain's `/font` and the web console's picker (`POST /api/font`). The
//! web console reads it for every page it serves and for every status
//! answer, so a page is drawn in the stored font from its first paint and an
//! open page follows a change at its next poll.
//!
//! A font is a matched pair: a sans for the page and the phone's chat, and
//! its monospace sibling for the terminal and code. The default, `system`,
//! is the look the page always had: the stacks it names, and no file of its
//! own. Each other pair is bundled with the web console
//! (`embra-web-ui/assets/fonts/`, the families' files unmodified, under the
//! SIL Open Font License 1.1) and named by the stylesheet with a family name
//! of its own (`Embra …`), so the default's stacks name none of them.
//!
//! The size is the terminal's text in pixels, [`SIZE_MIN`] to [`SIZE_MAX`];
//! the page's text is drawn [`page_scale`] times its own sizes, never below
//! them.

/// Upright or italic.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Style {
    Normal,
    Italic,
}

/// One file of a typeface: its name, its style and the weights it draws
/// (a range for a variable font, one weight for a static one).
#[derive(Debug, PartialEq, Eq)]
pub struct Face {
    pub file: &'static str,
    pub style: Style,
    pub weight: (u16, u16),
}

/// A typeface bundled with the web console: its directory under
/// `assets/fonts/` (with its `OFL.txt`), the family name the stylesheet
/// gives it, and its files.
#[derive(Debug, PartialEq, Eq)]
pub struct Typeface {
    pub dir: &'static str,
    pub family: &'static str,
    pub faces: &'static [Face],
}

const fn face(file: &'static str, style: Style, low: u16, high: u16) -> Face {
    Face { file, style, weight: (low, high) }
}

pub const INTER: Typeface = Typeface {
    dir: "inter",
    family: "Embra Inter",
    faces: &[face("inter.ttf", Style::Normal, 100, 900)],
};
pub const JETBRAINS_MONO: Typeface = Typeface {
    dir: "jetbrains-mono",
    family: "Embra JetBrains Mono",
    faces: &[face("jetbrains-mono.ttf", Style::Normal, 100, 800), face("jetbrains-mono-italic.ttf", Style::Italic, 100, 800)],
};
pub const IBM_PLEX_SANS: Typeface = Typeface {
    dir: "ibm-plex-sans",
    family: "Embra IBM Plex Sans",
    faces: &[face("ibm-plex-sans.ttf", Style::Normal, 100, 700)],
};
pub const IBM_PLEX_MONO: Typeface = Typeface {
    dir: "ibm-plex-mono",
    family: "Embra IBM Plex Mono",
    faces: &[
        face("ibm-plex-mono-regular.ttf", Style::Normal, 400, 400),
        face("ibm-plex-mono-bold.ttf", Style::Normal, 700, 700),
        face("ibm-plex-mono-italic.ttf", Style::Italic, 400, 400),
        face("ibm-plex-mono-bold-italic.ttf", Style::Italic, 700, 700),
    ],
};
pub const ATKINSON_HYPERLEGIBLE_NEXT: Typeface = Typeface {
    dir: "atkinson-hyperlegible-next",
    family: "Embra Atkinson Hyperlegible Next",
    faces: &[face("atkinson-hyperlegible-next.ttf", Style::Normal, 200, 800)],
};
pub const ATKINSON_HYPERLEGIBLE_MONO: Typeface = Typeface {
    dir: "atkinson-hyperlegible-mono",
    family: "Embra Atkinson Hyperlegible Mono",
    faces: &[
        face("atkinson-hyperlegible-mono.ttf", Style::Normal, 200, 800),
        face("atkinson-hyperlegible-mono-italic.ttf", Style::Italic, 200, 800),
    ],
};
pub const SOURCE_SANS_3: Typeface = Typeface {
    dir: "source-sans-3",
    family: "Embra Source Sans 3",
    faces: &[face("source-sans-3.ttf", Style::Normal, 200, 900)],
};
pub const SOURCE_CODE_PRO: Typeface = Typeface {
    dir: "source-code-pro",
    family: "Embra Source Code Pro",
    faces: &[face("source-code-pro.ttf", Style::Normal, 200, 900), face("source-code-pro-italic.ttf", Style::Italic, 200, 900)],
};

/// Every bundled typeface, each once.
pub const TYPEFACES: &[&Typeface] = &[
    &INTER,
    &JETBRAINS_MONO,
    &IBM_PLEX_SANS,
    &IBM_PLEX_MONO,
    &ATKINSON_HYPERLEGIBLE_NEXT,
    &ATKINSON_HYPERLEGIBLE_MONO,
    &SOURCE_SANS_3,
    &SOURCE_CODE_PRO,
];

/// One font: what the operator types, a line for a listing, and its two
/// typefaces (none for the default, which bundles nothing).
#[derive(Debug, PartialEq, Eq)]
pub struct Font {
    pub name: &'static str,
    pub note: &'static str,
    pub sans: Option<&'static Typeface>,
    pub mono: Option<&'static Typeface>,
}

/// The fonts, in the order a listing shows them. The first is the default.
pub const FONTS: &[Font] = &[
    Font { name: "system", note: "the look the page always had: the fonts the viewing machine has", sans: None, mono: None },
    Font { name: "jetbrains", note: "JetBrains Mono for the terminal and code, Inter for the page", sans: Some(&INTER), mono: Some(&JETBRAINS_MONO) },
    Font { name: "plex", note: "IBM Plex Mono and IBM Plex Sans", sans: Some(&IBM_PLEX_SANS), mono: Some(&IBM_PLEX_MONO) },
    Font {
        name: "atkinson",
        note: "Atkinson Hyperlegible Mono and Next, drawn for low vision",
        sans: Some(&ATKINSON_HYPERLEGIBLE_NEXT),
        mono: Some(&ATKINSON_HYPERLEGIBLE_MONO),
    },
    Font { name: "source", note: "Source Code Pro and Source Sans 3", sans: Some(&SOURCE_SANS_3), mono: Some(&SOURCE_CODE_PRO) },
];

/// The font of a machine that has stored none.
pub const DEFAULT: &str = FONTS[0].name;
/// The smallest terminal text, in pixels.
pub const SIZE_MIN: u16 = 12;
/// The largest terminal text, in pixels.
pub const SIZE_MAX: u16 = 32;
/// The terminal's text of a machine that has stored no size: the size the
/// page always drew it at.
pub const DEFAULT_SIZE: u16 = 15;

/// Where the machine's font and size are kept: one line, `<name> <size>`.
/// On STATE, so they travel with a backup; no tool reads STATE.
pub const STATE_FILE: &str = "/embra/state/font";

/// The font of that name, as the operator may have typed it.
pub fn find(name: &str) -> Option<&'static Font> {
    let name = name.trim();
    FONTS.iter().find(|font| font.name.eq_ignore_ascii_case(name))
}

/// The default font.
pub fn default_font() -> &'static Font {
    &FONTS[0]
}

/// A size as typed: a whole number of pixels within the bounds.
pub fn parse_size(text: &str) -> Option<u16> {
    text.trim().parse::<u16>().ok().filter(|s| (SIZE_MIN..=SIZE_MAX).contains(s))
}

/// The page's text at a terminal size: `size / 15` times its own sizes,
/// never below them.
pub fn page_scale(size: u16) -> f64 {
    (f64::from(size) / f64::from(DEFAULT_SIZE)).max(1.0)
}

/// The font and the size in force.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Look {
    pub font: &'static Font,
    pub size: u16,
}

impl Default for Look {
    fn default() -> Self {
        Look { font: default_font(), size: DEFAULT_SIZE }
    }
}

impl Look {
    /// The attributes a page's root is served with: the font's name, the
    /// size, and the two variables the stylesheet and the terminal read
    /// before anything is drawn.
    pub fn root_attributes(&self) -> String {
        format!("data-font=\"{}\" data-font-size=\"{}\" style=\"{}\"", self.font.name, self.size, self.root_style())
    }

    /// The root's `style`: the two variables, the terminal's size and the
    /// page's scale. The page writes it again when it shows another size.
    pub fn root_style(&self) -> String {
        format!("--term-fs:{}px;--font-scale:{}", self.size, scale_text(page_scale(self.size)))
    }
}

/// A scale as the stylesheet reads it: four decimals at most, no trailing
/// zero (`1`, `1.2`, `2.1333`).
pub fn scale_text(scale: f64) -> String {
    let text = format!("{scale:.4}");
    text.trim_end_matches('0').trim_end_matches('.').to_string()
}

/// The look a stored file names: a font's name and a size on its first
/// line. A name of no font of this build is the default font, and a size
/// that is missing or out of bounds is the default size, so a page is never
/// left without either.
pub fn from_stored(text: &str) -> Look {
    let mut words = text.lines().next().unwrap_or("").split_whitespace();
    let font = words.next().and_then(find).unwrap_or_else(default_font);
    let size = words.next().and_then(parse_size).unwrap_or(DEFAULT_SIZE);
    Look { font, size }
}

/// The look stored at `path`; the default when there is no file or it
/// cannot be read.
#[cfg(not(target_arch = "wasm32"))]
pub fn read(path: &std::path::Path) -> Look {
    match std::fs::read_to_string(path) {
        Ok(text) => from_stored(&text),
        Err(_) => Look::default(),
    }
}

/// What a write changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Change<'a> {
    Font(&'a str),
    Size(u16),
    Both(&'a str, u16),
}

/// The refusal of a name that is no font.
pub fn no_such_font(name: &str) -> String {
    format!("no font is called {:?}", name.trim())
}

/// The refusal of a size out of bounds.
pub fn size_bounds() -> String {
    format!("the size is a whole number of pixels from {SIZE_MIN} to {SIZE_MAX} (the default is {DEFAULT_SIZE})")
}

/// Change the stored look at `path`: the font, the size or both, the rest
/// kept. A name that is no font or a size out of bounds is refused and
/// nothing is written. The file is written beside its place and moved into
/// it, so a reader finds the old line or the new one; writes in one process
/// are taken one at a time.
#[cfg(not(target_arch = "wasm32"))]
pub fn write(path: &std::path::Path, change: Change<'_>) -> std::io::Result<Look> {
    use std::io::Write as _;
    static ONE_AT_A_TIME: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let invalid = |msg: String| std::io::Error::new(std::io::ErrorKind::InvalidInput, msg);
    let _held = ONE_AT_A_TIME.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut look = read(path);
    let (name, size) = match change {
        Change::Font(name) => (Some(name), None),
        Change::Size(size) => (None, Some(size)),
        Change::Both(name, size) => (Some(name), Some(size)),
    };
    if let Some(name) = name {
        look.font = find(name).ok_or_else(|| invalid(no_such_font(name)))?;
    }
    if let Some(size) = size {
        if !(SIZE_MIN..=SIZE_MAX).contains(&size) {
            return Err(invalid(size_bounds()));
        }
        look.size = size;
    }
    let mut beside = path.as_os_str().to_owned();
    beside.push(".new");
    let beside = std::path::PathBuf::from(beside);
    let written = (|| {
        let mut file = std::fs::File::create(&beside)?;
        writeln!(file, "{} {}", look.font.name, look.size)?;
        file.sync_all()?;
        std::fs::rename(&beside, path)
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&beside);
    }
    written.map(|()| look)
}

/// Forget the stored look: the machine is on the default font at the
/// default size again.
#[cfg(not(target_arch = "wasm32"))]
pub fn reset(path: &std::path::Path) -> std::io::Result<()> {
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("embra-font-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("a scratch directory");
        dir.join("font")
    }

    #[test]
    fn the_names_are_distinct_lowercase_words_the_first_is_the_default_and_bundles_nothing() {
        assert_eq!(DEFAULT, FONTS[0].name);
        assert_eq!((FONTS[0].sans, FONTS[0].mono), (None, None), "the default is the look the page always had");
        for (at, font) in FONTS.iter().enumerate() {
            assert!(
                !font.name.is_empty() && font.name.bytes().all(|b| b.is_ascii_lowercase() || b == b'-'),
                "{:?} is typed by an operator and written into an attribute",
                font.name
            );
            assert!(!font.note.is_empty() && !font.note.ends_with('.'), "{:?}", font.note);
            assert!(FONTS[..at].iter().all(|other| other.name != font.name), "{} twice", font.name);
            if at > 0 {
                assert!(font.sans.is_some() && font.mono.is_some(), "{}: a matched pair", font.name);
            }
        }
        // The command's own words can never be fonts.
        for word in ["reset", "size"] {
            assert!(find(word).is_none(), "{word}");
        }
    }

    #[test]
    fn every_typeface_is_bundled_once_under_a_family_name_of_its_own() {
        let used: Vec<&Typeface> = FONTS.iter().flat_map(|f| [f.sans, f.mono]).flatten().collect();
        for t in TYPEFACES {
            assert_eq!(used.iter().filter(|u| u.dir == t.dir).count(), 1, "{} serves one font", t.dir);
            assert!(t.family.starts_with("Embra "), "{}: the default's stacks name no bundled family", t.family);
            assert!(t.dir.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'), "{}", t.dir);
            for face in t.faces {
                // The web console looks a file up by its path, undecoded.
                assert!(face.file.ends_with(".ttf") && face.file.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'.'), "{}", face.file);
                assert!(face.weight.0 <= face.weight.1 && face.weight.0 >= 100 && face.weight.1 <= 900, "{}", face.file);
            }
            assert!(t.faces.iter().any(|f| f.style == Style::Normal && f.weight.0 <= 400 && 400 <= f.weight.1), "{}: an upright 400", t.dir);
        }
        assert_eq!(used.len(), TYPEFACES.len());
    }

    #[test]
    fn a_size_is_a_whole_number_of_pixels_within_its_bounds_and_the_page_never_shrinks() {
        assert_eq!(parse_size(" 18 "), Some(18));
        for out in ["11", "33", "0", "-1", "15.5", "large", ""] {
            assert_eq!(parse_size(out), None, "{out:?}");
        }
        assert_eq!(page_scale(SIZE_MIN), 1.0);
        assert_eq!(page_scale(DEFAULT_SIZE), 1.0);
        assert_eq!(page_scale(18), 1.2);
        assert!((page_scale(SIZE_MAX) - 32.0 / 15.0).abs() < 1e-9);
        assert_eq!(scale_text(1.0), "1");
        assert_eq!(scale_text(1.2), "1.2");
        assert_eq!(scale_text(32.0 / 15.0), "2.1333");
        assert_eq!(
            Look { font: find("plex").unwrap(), size: 18 }.root_attributes(),
            "data-font=\"plex\" data-font-size=\"18\" style=\"--term-fs:18px;--font-scale:1.2\""
        );
        assert_eq!(
            Look::default().root_attributes(),
            "data-font=\"system\" data-font-size=\"15\" style=\"--term-fs:15px;--font-scale:1\""
        );
    }

    #[test]
    fn a_stored_line_is_read_and_what_it_cannot_say_is_the_default() {
        assert_eq!(from_stored("plex 18\n"), Look { font: find("plex").unwrap(), size: 18 });
        assert_eq!(from_stored("plex\n"), Look { font: find("plex").unwrap(), size: DEFAULT_SIZE });
        assert_eq!(from_stored("a-font-of-a-later-release 20\n"), Look { font: default_font(), size: 20 });
        for stored in ["", "\n", "plex 99\n", "plex big\n"] {
            assert_eq!(from_stored(stored).size, DEFAULT_SIZE, "{stored:?}");
        }
    }

    #[test]
    fn a_font_and_a_size_are_written_each_keeping_the_other_and_forgotten() {
        let path = scratch("round-trip");
        assert_eq!(read(&path), Look::default(), "no file yet");
        assert_eq!(write(&path, Change::Font("Plex")).unwrap(), Look { font: find("plex").unwrap(), size: DEFAULT_SIZE });
        assert_eq!(write(&path, Change::Size(20)).unwrap(), Look { font: find("plex").unwrap(), size: 20 });
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "plex 20\n");
        assert_eq!(write(&path, Change::Font("atkinson")).unwrap().size, 20, "a font keeps the size");
        assert_eq!(write(&path, Change::Both("source", 12)).unwrap(), Look { font: find("source").unwrap(), size: 12 });
        assert_eq!(read(&path), Look { font: find("source").unwrap(), size: 12 });
        assert!(!std::path::Path::new(&format!("{}.new", path.display())).exists(), "nothing is left beside it");
        reset(&path).expect("a reset");
        assert!(!path.exists());
        reset(&path).expect("a second reset finds nothing and says nothing");
        assert_eq!(read(&path), Look::default());
    }

    #[test]
    fn a_name_that_is_no_font_or_a_size_out_of_bounds_is_refused_and_the_file_is_left_alone() {
        let path = scratch("refused");
        write(&path, Change::Both("plex", 18)).unwrap();
        let err = write(&path, Change::Font("comic")).expect_err("no such font");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
        assert_eq!(err.to_string(), "no font is called \"comic\"");
        let err = write(&path, Change::Size(40)).expect_err("too large");
        assert_eq!(err.to_string(), "the size is a whole number of pixels from 12 to 32 (the default is 15)");
        assert!(write(&path, Change::Both("plex", 11)).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "plex 18\n");
    }

    #[test]
    fn a_write_that_fails_leaves_nothing_beside_the_file() {
        let path = scratch("no-such").parent().unwrap().join("missing-dir").join("font");
        assert!(write(&path, Change::Font(DEFAULT)).is_err());
        assert!(!path.parent().unwrap().exists());
    }
}
