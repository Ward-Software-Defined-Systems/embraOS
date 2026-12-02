//! The readers of Word, Excel, PowerPoint and OpenDocument files: what the
//! brain's own child runs (`child.rs`), over the bytes of one document.
//!
//! An archive (Office Open XML, OpenDocument) is opened by its central
//! directory alone (`zip::ZipArchive`), never streamed by its local headers;
//! every part is read through a bound of our own, whatever size its header
//! declares. XML is read by quick-xml, which expands no DTD and no entity
//! but the five of XML itself. What comes out is Markdown: headings,
//! paragraphs, lists, tables, `## Page n`, `## Slide n`, `## Sheet n`, cut
//! where the caller stops reading. The bounds are estimates against hostile
//! files; a document that meets one is refused with the bound named.

use std::io::{Cursor, Read};

use quick_xml::events::{BytesRef, BytesStart, Event};
use serde::{Deserialize, Serialize};

use super::{DocumentRefusal, Format};

/// The most a reader takes of its stdin.
pub const DOCUMENT_BYTES_MAX: u64 = 256 << 20;
/// Entries in an archive.
pub const ENTRIES_MAX: usize = 10_000;
/// Bytes one part of an archive inflates to.
pub const ENTRY_BYTES_MAX: u64 = 64 << 20;
/// Bytes the parts of one archive inflate to, together.
pub const INFLATED_BYTES_MAX: u64 = 256 << 20;
/// Elements open inside one another.
pub const XML_DEPTH_MAX: usize = 256;

/// What the parent asks of a reader.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Op {
    /// What the document is, read no further than it takes to say so.
    Probe,
    /// Its text, from part `first` to part `last`.
    Read,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Request {
    pub op: Op,
    pub first: Option<u32>,
    pub last: Option<u32>,
    /// The reader stops writing text here; the answer is then cut.
    pub stop_after: usize,
}

/// What a reader read.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Rendered {
    pub format: Format,
    pub title: Option<String>,
    /// Pages, slides or sheets in the document; none for a word processor's.
    pub parts: Option<u32>,
    /// The parts read, first and last, when the format has parts.
    pub shown: Option<(u32, u32)>,
    pub text: String,
    /// The text went on past `stop_after`.
    pub cut: bool,
    /// What the header says of the document beside its text.
    pub notes: Vec<String>,
}

/// A refusal before the parent names the file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Refusal {
    OldWord,
    OldPowerPoint,
    Protected,
    Damaged { format: String, reason: String },
    NotADocument,
    Bound { what: String },
    Range { what: String },
}

impl Refusal {
    pub fn named(self, name: &str) -> DocumentRefusal {
        let name = name.to_string();
        match self {
            Refusal::OldWord => DocumentRefusal::OldWord { name },
            Refusal::OldPowerPoint => DocumentRefusal::OldPowerPoint { name },
            Refusal::Protected => DocumentRefusal::Protected { name },
            Refusal::Damaged { format, reason } => DocumentRefusal::Damaged { name, format, reason },
            Refusal::NotADocument => DocumentRefusal::NotADocument { name },
            Refusal::Bound { what } => DocumentRefusal::Bound { name, what },
            Refusal::Range { what } => DocumentRefusal::Range { name, what },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Answer {
    Read(Rendered),
    Refused(Refusal),
}

pub fn damaged(format: Format, reason: impl std::fmt::Display) -> Refusal {
    Refusal::Damaged { format: format.name().to_string(), reason: reason.to_string() }
}

/// The text a reader writes, to a bound: past `stop_after` bytes it is cut
/// on a character boundary and nothing more is taken.
pub struct Out {
    pub text: String,
    stop_after: usize,
    pub cut: bool,
}

impl Out {
    pub fn new(stop_after: usize) -> Self {
        Self { text: String::new(), stop_after, cut: false }
    }

    /// False once the text is full: the reader stops.
    pub fn push(&mut self, s: &str) -> bool {
        if self.cut {
            return false;
        }
        self.text.push_str(s);
        if self.text.len() > self.stop_after {
            let mut end = self.stop_after;
            while !self.text.is_char_boundary(end) {
                end -= 1;
            }
            self.text.truncate(end);
            self.cut = true;
            return false;
        }
        true
    }

    /// A block of its own: a blank line before it when the text has any.
    pub fn block(&mut self, s: &str) -> bool {
        if !self.text.is_empty() && !self.text.ends_with("\n\n") {
            let sep = if self.text.ends_with('\n') { "\n" } else { "\n\n" };
            if !self.push(sep) {
                return false;
            }
        }
        self.push(s) && self.push("\n")
    }

    /// A line right under the one before (a list's next item).
    pub fn line(&mut self, s: &str) -> bool {
        if !self.text.is_empty() && !self.text.ends_with('\n') && !self.push("\n") {
            return false;
        }
        self.push(s) && self.push("\n")
    }
}

/// An archive opened by its central directory, every part read to bounds.
pub struct Archive<'a> {
    zip: zip::ZipArchive<Cursor<&'a [u8]>>,
    inflated: u64,
    format: Format,
}

impl<'a> Archive<'a> {
    pub fn open(bytes: &'a [u8], format: Format) -> Result<Self, Refusal> {
        let zip = zip::ZipArchive::new(Cursor::new(bytes)).map_err(|e| damaged(format, format!("its archive cannot be opened ({e})")))?;
        if zip.len() > ENTRIES_MAX {
            return Err(Refusal::Bound {
                what: format!("holds {} parts in its archive; a reader opens archives of {ENTRIES_MAX} at most (a bound against hostile files)", zip.len()),
            });
        }
        Ok(Self { zip, inflated: 0, format })
    }

    pub fn set_format(&mut self, format: Format) {
        self.format = format;
    }

    /// A part's bytes, none when there is no such part.
    pub fn read(&mut self, name: &str) -> Result<Option<Vec<u8>>, Refusal> {
        let Some(index) = self.zip.index_for_name(name) else {
            return Ok(None);
        };
        let format = self.format;
        let mut part = self.zip.by_index(index).map_err(|e| damaged(format, format!("its part {name} cannot be read ({e})")))?;
        if part.encrypted() {
            return Err(Refusal::Protected);
        }
        let mut bytes = Vec::new();
        (&mut part)
            .take(ENTRY_BYTES_MAX + 1)
            .read_to_end(&mut bytes)
            .map_err(|e| damaged(format, format!("its part {name} cannot be read ({e})")))?;
        if bytes.len() as u64 > ENTRY_BYTES_MAX {
            return Err(Refusal::Bound {
                what: format!("has a part ({name}) of more than {} MiB once inflated; a reader takes {} MiB a part at most (a bound against hostile files)", ENTRY_BYTES_MAX >> 20, ENTRY_BYTES_MAX >> 20),
            });
        }
        self.inflated += bytes.len() as u64;
        if self.inflated > INFLATED_BYTES_MAX {
            return Err(Refusal::Bound {
                what: format!("inflates to more than {} MiB; a reader takes {} MiB of one archive at most (a bound against hostile files)", INFLATED_BYTES_MAX >> 20, INFLATED_BYTES_MAX >> 20),
            });
        }
        Ok(Some(bytes))
    }

    /// A part as text (an invalid byte read as U+FFFD).
    pub fn text(&mut self, name: &str) -> Result<Option<String>, Refusal> {
        Ok(self.read(name)?.map(|b| String::from_utf8_lossy(&b).into_owned()))
    }
}

/// An XML reader that counts the elements open, to [`XML_DEPTH_MAX`].
pub struct Xml<'a> {
    reader: quick_xml::Reader<&'a [u8]>,
    depth: usize,
    format: Format,
}

impl<'a> Xml<'a> {
    pub fn new(text: &'a str, format: Format) -> Self {
        Self { reader: quick_xml::Reader::from_str(text), depth: 0, format }
    }

    pub fn next(&mut self) -> Result<Event<'a>, Refusal> {
        let event = self.reader.read_event().map_err(|e| damaged(self.format, format!("its XML does not parse ({e})")))?;
        match &event {
            Event::Start(_) => {
                self.depth += 1;
                if self.depth > XML_DEPTH_MAX {
                    return Err(Refusal::Bound {
                        what: format!("nests its XML deeper than {XML_DEPTH_MAX} elements; a reader follows {XML_DEPTH_MAX} at most (a bound against hostile files)"),
                    });
                }
            }
            Event::End(_) => self.depth = self.depth.saturating_sub(1),
            _ => {}
        }
        Ok(event)
    }

    /// Past the element just opened, to its end.
    pub fn skip(&mut self) -> Result<(), Refusal> {
        let mut open = 1usize;
        loop {
            match self.next()? {
                Event::Start(_) => open += 1,
                Event::End(_) => {
                    open -= 1;
                    if open == 0 {
                        return Ok(());
                    }
                }
                Event::Eof => return Ok(()),
                _ => {}
            }
        }
    }
}

/// An element's or attribute's name without its prefix, as bytes.
pub fn local(name: &str) -> &[u8] {
    name.rsplit_once(':').map_or(name, |(_, l)| l).as_bytes()
}

/// An attribute by its name without the prefix.
pub fn attr(e: &BytesStart<'_>, name: &[u8]) -> Option<String> {
    e.attributes()
        .flatten()
        .find(|a| local(a.key.as_ref()) == name)
        .and_then(|a| a.normalized_value(quick_xml::XmlVersion::Implicit1_0).ok().map(|v| v.into_owned()))
}

/// An attribute of a namespace by its name without the prefix: `r:id`
/// beside a plain `id` of the same element.
pub fn prefixed_attr(e: &BytesStart<'_>, name: &[u8]) -> Option<String> {
    e.attributes()
        .flatten()
        .find(|a| a.key.as_ref().contains(':') && local(a.key.as_ref()) == name)
        .and_then(|a| a.normalized_value(quick_xml::XmlVersion::Implicit1_0).ok().map(|v| v.into_owned()))
}

/// The text a reference stands for: a character, or one of XML's five
/// entities; any other stays as written (no DTD is read).
pub fn reference(r: &BytesRef<'_>) -> String {
    if let Ok(Some(c)) = r.resolve_char_ref() {
        return c.to_string();
    }
    match &**r {
        "amp" => "&".into(),
        "lt" => "<".into(),
        "gt" => ">".into(),
        "quot" => "\"".into(),
        "apos" => "'".into(),
        other => format!("&{other};"),
    }
}

/// The text of every element named `name` in `xml`, joined: a title in a
/// part of properties (`dc:title`).
pub fn first_text(xml: &str, name: &[u8], format: Format) -> Result<Option<String>, Refusal> {
    let mut x = Xml::new(xml, format);
    let mut inside = false;
    let mut text = String::new();
    loop {
        match x.next()? {
            Event::Start(e) if local(e.name().as_ref()) == name => inside = true,
            Event::End(e) if local(e.name().as_ref()) == name => {
                let t = text.trim();
                return Ok((!t.is_empty()).then(|| t.to_string()));
            }
            Event::Text(t) if inside => text.push_str(&t.xml10_content()),
            Event::GeneralRef(r) if inside => text.push_str(&reference(&r)),
            Event::Eof => return Ok(None),
            _ => {}
        }
    }
}

/// A table as Markdown: the first row as the header, every row as wide as
/// the widest, `|` escaped and a line break written `<br>`.
pub fn markdown_table(rows: &[Vec<String>]) -> String {
    let width = rows.iter().map(Vec::len).max().unwrap_or(0);
    if width == 0 {
        return String::new();
    }
    let cell = |s: &str| s.trim().replace('|', "\\|").replace("\r\n", "<br>").replace('\n', "<br>");
    let line = |row: &[String]| {
        let mut l = String::from("|");
        for i in 0..width {
            l.push(' ');
            l.push_str(&cell(row.get(i).map(String::as_str).unwrap_or("")));
            l.push_str(" |");
        }
        l
    };
    let mut out = line(&rows[0]);
    out.push('\n');
    out.push('|');
    for _ in 0..width {
        out.push_str(" --- |");
    }
    for row in &rows[1..] {
        out.push('\n');
        out.push_str(&line(row));
    }
    out
}

/// Which of a document's `count` parts a request reads: 1-based, inclusive.
pub fn range_of(request: &Request, count: u32, what: &str) -> Result<(u32, u32), Refusal> {
    let first = request.first.unwrap_or(1);
    let last = request.last.unwrap_or(count).min(count);
    if first == 0 || request.last == Some(0) {
        let zero = if first == 0 { "first=0" } else { "last=0" };
        return Err(Refusal::Range { what: format!("counts its {what} from 1; {zero} names none") });
    }
    if count == 0 {
        return Err(Refusal::Range { what: format!("has no {what}") });
    }
    if first > count {
        return Err(Refusal::Range { what: format!("has {}; first={first} is past the last", super::counted(count, what)) });
    }
    if last < first {
        return Err(Refusal::Range {
            what: format!("is read from first to last; last={} comes before first={first}", request.last.unwrap_or(last)),
        });
    }
    Ok((first, last))
}

/// The document a reader is handed, read: what its container holds, by its
/// content (never its name), and its text as the request asks.
pub fn read_document(bytes: &[u8], request: &Request) -> Answer {
    let result = std::panic::catch_unwind(|| read_inner(bytes, request));
    match result {
        Ok(Ok(rendered)) => Answer::Read(rendered),
        Ok(Err(refusal)) => Answer::Refused(refusal),
        Err(panic) => {
            let what = panic
                .downcast_ref::<&str>()
                .map(|s| s.to_string())
                .or_else(|| panic.downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "a fault".to_string());
            Answer::Refused(Refusal::Damaged {
                format: "document".to_string(),
                reason: format!("the reader stopped on it ({})", crate::tools::sessions::truncate_str(&what, 200)),
            })
        }
    }
}

fn read_inner(bytes: &[u8], request: &Request) -> Result<Rendered, Refusal> {
    match super::container(bytes) {
        Some(super::Container::Zip) => read_zip(bytes, request),
        Some(super::Container::Ole) => read_ole(bytes, request),
        // A PDF goes to Poppler, never here.
        Some(super::Container::Pdf) | None => Err(Refusal::NotADocument),
    }
}

/// The main part's content type in `[Content_Types].xml`, as a format.
fn office_format(types: &str) -> Option<Format> {
    let mut x = Xml::new(types, Format::Docx);
    while let Ok(event) = x.next() {
        match event {
            Event::Empty(e) | Event::Start(e) if local(e.name().as_ref()) == b"Override" => {
                let t = attr(&e, b"ContentType").unwrap_or_default();
                if t.contains("wordprocessingml.document.main") || t.contains("wordprocessingml.template.main") || t.contains("ms-word.document.macroEnabled.main") || t.contains("ms-word.template.macroEnabledTemplate.main") {
                    return Some(Format::Docx);
                }
                if t.contains("spreadsheetml.sheet.main") || t.contains("spreadsheetml.template.main") || t.contains("ms-excel.sheet.macroEnabled.main") || t.contains("ms-excel.template.macroEnabled.main") {
                    return Some(Format::Xlsx);
                }
                if t.contains("ms-excel.sheet.binary.macroEnabled.main") {
                    return Some(Format::Xlsb);
                }
                if t.contains("presentationml.presentation.main") || t.contains("presentationml.slideshow.main") || t.contains("presentationml.template.main") || t.contains("ms-powerpoint.presentation.macroEnabled.main") || t.contains("ms-powerpoint.slideshow.macroEnabled.main") || t.contains("ms-powerpoint.template.macroEnabled.main") {
                    return Some(Format::Pptx);
                }
            }
            Event::Eof => return None,
            _ => {}
        }
    }
    None
}

/// The part a format's main content type names (`/word/document.xml`).
pub fn main_part(types: &str, format: Format) -> Option<String> {
    let mut x = Xml::new(types, format);
    while let Ok(event) = x.next() {
        match event {
            Event::Empty(e) | Event::Start(e) if local(e.name().as_ref()) == b"Override" => {
                let t = attr(&e, b"ContentType").unwrap_or_default();
                if t.ends_with(".main+xml") || t.ends_with(".main") {
                    return attr(&e, b"PartName").map(|p| p.trim_start_matches('/').to_string());
                }
            }
            Event::Eof => return None,
            _ => {}
        }
    }
    None
}

fn read_zip(bytes: &[u8], request: &Request) -> Result<Rendered, Refusal> {
    let mut archive = Archive::open(bytes, Format::Docx)?;
    // OpenDocument names itself in its first part, `mimetype`.
    if let Some(mimetype) = archive.text("mimetype")? {
        let mimetype = mimetype.trim().to_string();
        let format = if mimetype.starts_with("application/vnd.oasis.opendocument.text") {
            Format::Odt
        } else if mimetype.starts_with("application/vnd.oasis.opendocument.spreadsheet") {
            Format::Ods
        } else if mimetype.starts_with("application/vnd.oasis.opendocument.presentation") {
            Format::Odp
        } else {
            return Err(Refusal::NotADocument);
        };
        archive.set_format(format);
        if let Some(manifest) = archive.text("META-INF/manifest.xml")?
            && manifest.contains("encryption-data")
        {
            return Err(Refusal::Protected);
        }
        return match format {
            // A spreadsheet's title is in its meta.xml, as a text's and a
            // presentation's are (`odf::read` reads theirs).
            Format::Ods => {
                let mut rendered = super::sheet::read(bytes, format, request)?;
                if let Some(meta) = archive.text("meta.xml")? {
                    rendered.title = first_text(&meta, b"title", format)?;
                }
                Ok(rendered)
            }
            _ => super::odf::read(&mut archive, format, request),
        };
    }
    let types = archive.text("[Content_Types].xml")?.ok_or(Refusal::NotADocument)?;
    let format = office_format(&types).ok_or(Refusal::NotADocument)?;
    archive.set_format(format);
    let macros = types.contains("macroEnabled");
    let mut rendered = match format {
        Format::Docx => super::docx::read(&mut archive, &types, request)?,
        Format::Pptx => super::pptx::read(&mut archive, &types, request)?,
        _ => super::sheet::read(bytes, format, request)?,
    };
    if macros {
        rendered.notes.push("macro-enabled: its macros are not run".to_string());
    }
    if rendered.title.is_none()
        && let Some(core) = archive.text("docProps/core.xml")?
    {
        rendered.title = first_text(&core, b"title", format)?;
    }
    Ok(rendered)
}

fn read_ole(bytes: &[u8], request: &Request) -> Result<Rendered, Refusal> {
    let file = cfb::CompoundFile::open(Cursor::new(bytes)).map_err(|e| damaged(Format::Xls, format!("its compound file cannot be opened ({e})")))?;
    if file.is_stream("/EncryptionInfo") || file.is_stream("/EncryptedPackage") {
        return Err(Refusal::Protected);
    }
    if file.is_stream("/WordDocument") {
        return Err(Refusal::OldWord);
    }
    if file.is_stream("/PowerPoint Document") {
        return Err(Refusal::OldPowerPoint);
    }
    if file.is_stream("/Workbook") || file.is_stream("/Book") {
        return super::sheet::read(bytes, Format::Xls, request);
    }
    Err(Refusal::NotADocument)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::io::Write;

    /// An archive of the parts given, each stored as named.
    pub(crate) fn zip_of(parts: &[(&str, &[u8])]) -> Vec<u8> {
        let mut w = zip::ZipWriter::new(Cursor::new(Vec::new()));
        let options = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
        for (name, bytes) in parts {
            w.start_file(*name, options).unwrap();
            w.write_all(bytes).unwrap();
        }
        w.finish().unwrap().into_inner()
    }

    /// The twins, the templates and the slide shows are read as their base
    /// format, told by the content type `[Content_Types].xml` gives the main
    /// part, never by an extension; the web console's attach list names
    /// their extensions (embra-web
    /// `the_three_copies_of_the_attach_list_name_the_same_extensions`).
    #[test]
    fn a_twin_a_template_and_a_slide_show_are_read_as_their_base_format() {
        let types = |t: &str| format!(r#"<Types><Override PartName="/main.xml" ContentType="application/{t}"/></Types>"#);
        for (t, format) in [
            ("vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml", Format::Docx),
            ("vnd.ms-word.document.macroEnabled.main+xml", Format::Docx),
            ("vnd.openxmlformats-officedocument.wordprocessingml.template.main+xml", Format::Docx),
            ("vnd.ms-word.template.macroEnabledTemplate.main+xml", Format::Docx),
            ("vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml", Format::Xlsx),
            ("vnd.ms-excel.sheet.macroEnabled.main+xml", Format::Xlsx),
            ("vnd.openxmlformats-officedocument.spreadsheetml.template.main+xml", Format::Xlsx),
            ("vnd.ms-excel.template.macroEnabled.main+xml", Format::Xlsx),
            ("vnd.ms-excel.sheet.binary.macroEnabled.main", Format::Xlsb),
            ("vnd.openxmlformats-officedocument.presentationml.presentation.main+xml", Format::Pptx),
            ("vnd.ms-powerpoint.presentation.macroEnabled.main+xml", Format::Pptx),
            ("vnd.openxmlformats-officedocument.presentationml.slideshow.main+xml", Format::Pptx),
            ("vnd.ms-powerpoint.slideshow.macroEnabled.main+xml", Format::Pptx),
            ("vnd.openxmlformats-officedocument.presentationml.template.main+xml", Format::Pptx),
            ("vnd.ms-powerpoint.template.macroEnabled.main+xml", Format::Pptx),
        ] {
            assert_eq!(office_format(&types(t)), Some(format), "{t}");
        }
        assert_eq!(office_format(&types("vnd.openxmlformats-officedocument.drawingml.chart+xml")), None);
    }

    pub(crate) fn read_all(bytes: &[u8]) -> Answer {
        read_document(bytes, &Request { op: Op::Read, first: None, last: None, stop_after: 1 << 20 })
    }

    pub(crate) fn rendered(bytes: &[u8]) -> Rendered {
        match read_all(bytes) {
            Answer::Read(r) => r,
            Answer::Refused(f) => panic!("refused: {f:?}"),
        }
    }

    #[test]
    fn the_text_is_cut_on_a_character_at_its_bound_and_nothing_more_is_taken() {
        let mut out = Out::new(5);
        assert!(out.push("abc"));
        assert!(!out.push("dé"), "a three-byte write past five is cut");
        assert_eq!(out.text, "abcd");
        assert!(out.cut);
        assert!(!out.push("more"));
        assert_eq!(out.text, "abcd");
    }

    #[test]
    fn a_table_is_markdown_with_its_bars_escaped_and_every_row_as_wide_as_the_widest() {
        let rows = vec![
            vec!["Name".to_string(), "Value".to_string()],
            vec!["a|b".to_string()],
            vec!["two\nlines".to_string(), "x".to_string()],
        ];
        assert_eq!(markdown_table(&rows), "| Name | Value |\n| --- | --- |\n| a\\|b |  |\n| two<br>lines | x |");
        assert_eq!(markdown_table(&[]), "");
    }

    #[test]
    fn a_range_counts_from_one_and_stays_within_the_parts_there_are() {
        let req = |first, last| Request { op: Op::Read, first, last, stop_after: 10 };
        assert_eq!(range_of(&req(None, None), 5, "slides"), Ok((1, 5)));
        assert_eq!(range_of(&req(Some(2), Some(9)), 5, "slides"), Ok((2, 5)));
        assert_eq!(range_of(&req(Some(0), None), 5, "slides"), Err(Refusal::Range { what: "counts its slides from 1; first=0 names none".into() }));
        assert_eq!(range_of(&req(Some(6), None), 5, "slides"), Err(Refusal::Range { what: "has 5 slides; first=6 is past the last".into() }));
        assert_eq!(range_of(&req(Some(2), None), 1, "sheets"), Err(Refusal::Range { what: "has 1 sheet; first=2 is past the last".into() }));
        assert_eq!(
            range_of(&req(Some(4), Some(3)), 5, "slides"),
            Err(Refusal::Range { what: "is read from first to last; last=3 comes before first=4".into() })
        );
    }

    #[test]
    fn an_archive_with_too_many_parts_or_a_part_that_inflates_past_its_bound_is_refused() {
        // A part of zeros compresses to almost nothing and inflates past the bound.
        let zeros = vec![0u8; (ENTRY_BYTES_MAX + 1) as usize];
        let bomb = zip_of(&[("[Content_Types].xml", br#"<Types><Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/></Types>"#), ("word/document.xml", &zeros)]);
        assert!(bomb.len() < 1 << 20, "the archive is small: {}", bomb.len());
        match read_all(&bomb) {
            Answer::Refused(Refusal::Bound { what }) => assert!(what.contains("word/document.xml") && what.contains("64 MiB"), "{what}"),
            other => panic!("{other:?}"),
        }
        let names: Vec<String> = (0..=ENTRIES_MAX).map(|i| format!("p{i}")).collect();
        let parts: Vec<(&str, &[u8])> = names.iter().map(|n| (n.as_str(), &b""[..])).collect();
        match read_all(&zip_of(&parts)) {
            Answer::Refused(Refusal::Bound { what }) => assert!(what.contains("10001 parts"), "{what}"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn xml_nested_past_its_bound_is_refused() {
        let deep = format!("{}{}", "<a>".repeat(XML_DEPTH_MAX + 1), "</a>".repeat(XML_DEPTH_MAX + 1));
        let mut x = Xml::new(&deep, Format::Docx);
        let refused = loop {
            match x.next() {
                Ok(Event::Eof) => panic!("read to its end"),
                Ok(_) => {}
                Err(e) => break e,
            }
        };
        assert!(matches!(refused, Refusal::Bound { ref what } if what.contains("deeper than 256")), "{refused:?}");
    }

    #[test]
    fn a_zip_that_is_no_office_document_and_an_old_or_protected_compound_file_are_refused_by_name() {
        assert_eq!(read_all(&zip_of(&[("notes.txt", b"x")])), Answer::Refused(Refusal::NotADocument));
        let ole = |stream: &str| {
            let mut file = cfb::CompoundFile::create(Cursor::new(Vec::new())).unwrap();
            file.create_stream(stream).unwrap().write_all(b"x").unwrap();
            file.into_inner().into_inner()
        };
        assert_eq!(read_all(&ole("/WordDocument")), Answer::Refused(Refusal::OldWord));
        assert_eq!(read_all(&ole("/PowerPoint Document")), Answer::Refused(Refusal::OldPowerPoint));
        assert_eq!(read_all(&ole("/EncryptionInfo")), Answer::Refused(Refusal::Protected));
        assert_eq!(read_all(&ole("/Something")), Answer::Refused(Refusal::NotADocument));
        // A protected OpenDocument file.
        let odt = zip_of(&[("mimetype", b"application/vnd.oasis.opendocument.text"), ("META-INF/manifest.xml", b"<manifest><file-entry><encryption-data/></file-entry></manifest>")]);
        assert_eq!(read_all(&odt), Answer::Refused(Refusal::Protected));
        // A PDF is Poppler's, never this reader's.
        assert_eq!(read_all(b"%PDF-1.4"), Answer::Refused(Refusal::NotADocument));
    }
}
