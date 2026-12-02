//! OpenDocument text (.odt) and presentations (.odp): `content.xml` read as
//! Markdown. A heading carries its outline level, a list item its depth, a
//! table its rows (a repeated row or cell is written as many times as it
//! repeats, to a bound, and the empty ones a row ends with are dropped), a
//! note its mark with its text after the document's. Tracked changes and
//! comments are not read. A presentation's pages are its slides, each with
//! its title, its text and its notes. The title is `meta.xml`'s.

use quick_xml::events::Event;

use super::office::{attr, first_text, local, markdown_table, range_of, reference, Archive, Op, Out, Rendered, Refusal, Request, Xml};
use super::Format;

/// Times a repeated row or cell is written at most.
const REPEAT_MAX: usize = 256;

/// A table being read.
#[derive(Default)]
struct Table {
    rows: Vec<Vec<String>>,
    row_repeat: usize,
    cell: Option<(String, usize)>,
}

impl Table {
    fn end_cell(&mut self) {
        if let Some((text, repeat)) = self.cell.take()
            && let Some(row) = self.rows.last_mut()
        {
            let n = if text.trim().is_empty() { repeat.min(REPEAT_MAX) } else { repeat.clamp(1, REPEAT_MAX) };
            for _ in 0..n.max(1) {
                row.push(text.clone());
            }
        }
    }

    fn end_row(&mut self) {
        let Some(mut row) = self.rows.pop() else { return };
        while row.last().is_some_and(|c| c.trim().is_empty()) {
            row.pop();
        }
        if row.is_empty() {
            return;
        }
        for _ in 0..self.row_repeat.clamp(1, REPEAT_MAX) {
            self.rows.push(row.clone());
        }
    }
}

/// What the walk of `content.xml` hands its caller: a block of text, a
/// list item at its depth, a table, a page's start and end.
enum Piece {
    Heading(u8, String),
    Para(String),
    Item(usize, String),
    Table(String),
    PageStart { hidden: bool },
    PageEnd,
    /// A presentation frame's paragraph: title, notes or other.
    Frame { kind: Option<String>, notes: bool, depth: usize, text: String },
    /// A picture that stands in no paragraph (a slide's): `[picture]`, or
    /// `[picture: <its description>]`. One anchored in a paragraph goes
    /// into the paragraph's text, as the DOCX reader writes it.
    Picture { notes: bool, text: String },
}

/// The walk: every piece of `content.xml`'s body in order, and the notes
/// the text marks. `sink` returns false to stop.
fn walk(xml: &str, format: Format, presentation: bool, mut sink: impl FnMut(Piece) -> bool) -> Result<Vec<(String, String)>, Refusal> {
    let mut x = Xml::new(xml, format);
    let mut paras: Vec<(String, Option<u8>)> = Vec::new();
    let mut links: Vec<(usize, Option<String>)> = Vec::new();
    let mut tables: Vec<Table> = Vec::new();
    let mut list_depth = 0usize;
    let mut notes: Vec<(String, String)> = Vec::new();
    let (mut mark, mut in_mark, mut in_note_body) = (String::new(), false, 0usize);
    let mut note_text = String::new();
    let mut frame_kind: Option<String> = None;
    let mut in_notes_page = false;
    // A picture open (`draw:image` in its `draw:frame`): its title and its
    // description (`svg:title`, `svg:desc`), and which of the two is being
    // read.
    let mut picture: Option<(String, String)> = None;
    let mut alt_in: Option<bool> = None;
    loop {
        let event = x.next()?;
        match event {
            Event::Start(ref e) | Event::Empty(ref e) => {
                let empty = matches!(event, Event::Empty(_));
                match local(e.name().as_ref()) {
                    b"h" if !empty => paras.push((String::new(), Some(attr(e, b"outline-level").and_then(|v| v.parse().ok()).unwrap_or(1u8).clamp(1, 6)))),
                    b"p" if !empty => paras.push((String::new(), None)),
                    b"list" if !empty => list_depth += 1,
                    b"s" => {
                        let n = attr(e, b"c").and_then(|v| v.parse::<usize>().ok()).unwrap_or(1).min(1000);
                        if let Some(p) = paras.last_mut() {
                            p.0.push_str(&" ".repeat(n));
                        }
                    }
                    b"tab" => {
                        if let Some(p) = paras.last_mut() {
                            p.0.push('\t');
                        }
                    }
                    b"line-break" => {
                        if let Some(p) = paras.last_mut() {
                            p.0.push('\n');
                        }
                    }
                    b"a" if !empty => {
                        let start = paras.last().map(|p| p.0.len()).unwrap_or(0);
                        links.push((start, attr(e, b"href")));
                    }
                    b"note" if !empty => mark.clear(),
                    b"note-citation" if !empty => in_mark = true,
                    b"note-body" if !empty => {
                        in_note_body += 1;
                        note_text.clear();
                    }
                    b"tracked-changes" | b"annotation" if !empty => x.skip()?,
                    b"table" if !empty => tables.push(Table::default()),
                    b"table-row" if !empty => {
                        if let Some(t) = tables.last_mut() {
                            t.rows.push(Vec::new());
                            t.row_repeat = attr(e, b"number-rows-repeated").and_then(|v| v.parse().ok()).unwrap_or(1);
                        }
                    }
                    b"table-cell" | b"covered-table-cell" => {
                        if let Some(t) = tables.last_mut() {
                            t.cell = Some((String::new(), attr(e, b"number-columns-repeated").and_then(|v| v.parse().ok()).unwrap_or(1)));
                            if empty {
                                t.end_cell();
                            }
                        }
                    }
                    b"page" if presentation && !empty => {
                        let hidden = attr(e, b"visibility").as_deref() == Some("hidden");
                        if !sink(Piece::PageStart { hidden }) {
                            return Ok(notes);
                        }
                    }
                    b"notes" if presentation && !empty => in_notes_page = true,
                    b"frame" if presentation && !empty => frame_kind = attr(e, b"class"),
                    b"image" => picture = Some((String::new(), String::new())),
                    b"title" | b"desc" if !empty && picture.is_some() => alt_in = Some(local(e.name().as_ref()) == b"desc"),
                    _ => {}
                }
            }
            Event::End(ref e) => match local(e.name().as_ref()) {
                b"h" | b"p" => {
                    let Some((text, level)) = paras.pop() else { continue };
                    let text = text.trim().to_string();
                    if in_note_body > 0 {
                        if !note_text.is_empty() {
                            note_text.push(' ');
                        }
                        note_text.push_str(&text);
                        continue;
                    }
                    if text.is_empty() {
                        continue;
                    }
                    if let Some(t) = tables.last_mut() {
                        if let Some((cell, _)) = t.cell.as_mut() {
                            if !cell.is_empty() {
                                cell.push('\n');
                            }
                            cell.push_str(&text);
                        }
                        continue;
                    }
                    let piece = if presentation {
                        Piece::Frame { kind: frame_kind.clone(), notes: in_notes_page, depth: list_depth, text }
                    } else if let Some(level) = level {
                        Piece::Heading(level, text)
                    } else if list_depth > 0 {
                        Piece::Item(list_depth, text)
                    } else {
                        Piece::Para(text)
                    };
                    if !sink(piece) {
                        return Ok(notes);
                    }
                }
                b"list" => list_depth = list_depth.saturating_sub(1),
                b"a" => {
                    if let Some((start, Some(href))) = links.pop()
                        && let Some(p) = paras.last_mut()
                        && p.0.len() > start
                    {
                        p.0.insert(start, '[');
                        p.0.push_str(&format!("]({href})"));
                    }
                }
                b"note-citation" => {
                    in_mark = false;
                    if let Some(p) = paras.last_mut() {
                        p.0.push_str(&format!("[^{}]", mark.trim()));
                    }
                }
                b"note-body" => {
                    in_note_body = in_note_body.saturating_sub(1);
                    let text = note_text.split_whitespace().collect::<Vec<_>>().join(" ");
                    if !text.is_empty() {
                        notes.push((mark.trim().to_string(), text));
                    }
                }
                b"table-cell" | b"covered-table-cell" => {
                    if let Some(t) = tables.last_mut() {
                        t.end_cell();
                    }
                }
                b"table-row" => {
                    if let Some(t) = tables.last_mut() {
                        t.end_row();
                    }
                }
                b"table" => {
                    let Some(table) = tables.pop() else { continue };
                    let md = markdown_table(&table.rows);
                    if md.is_empty() {
                        continue;
                    }
                    if let Some(outer) = tables.last_mut()
                        && let Some((cell, _)) = outer.cell.as_mut()
                    {
                        cell.push_str(&md);
                        continue;
                    }
                    if !sink(Piece::Table(md)) {
                        return Ok(notes);
                    }
                }
                b"page" if presentation => {
                    if !sink(Piece::PageEnd) {
                        return Ok(notes);
                    }
                }
                b"notes" if presentation => in_notes_page = false,
                b"title" | b"desc" => alt_in = None,
                b"frame" => {
                    if presentation {
                        frame_kind = None;
                    }
                    if let Some((title, desc)) = picture.take() {
                        let alt = if desc.trim().is_empty() { title } else { desc };
                        let alt = alt.split_whitespace().collect::<Vec<_>>().join(" ");
                        let named = if alt.is_empty() { "[picture]".to_string() } else { format!("[picture: {alt}]") };
                        if let Some(p) = paras.last_mut() {
                            p.0.push_str(&format!(" {named} "));
                        } else if !sink(Piece::Picture { notes: in_notes_page, text: named }) {
                            return Ok(notes);
                        }
                    }
                }
                _ => {}
            },
            Event::Text(t) => {
                let text = t.xml10_content();
                if let (Some(is_desc), Some((title, desc))) = (alt_in, picture.as_mut()) {
                    if is_desc { desc.push_str(&text) } else { title.push_str(&text) }
                } else if in_mark {
                    mark.push_str(&text);
                } else if let Some(p) = paras.last_mut() {
                    p.0.push_str(&text);
                }
            }
            Event::GeneralRef(r) => {
                let text = reference(&r);
                if let (Some(is_desc), Some((title, desc))) = (alt_in, picture.as_mut()) {
                    if is_desc { desc.push_str(&text) } else { title.push_str(&text) }
                } else if in_mark {
                    mark.push_str(&text);
                } else if let Some(p) = paras.last_mut() {
                    p.0.push_str(&text);
                }
            }
            Event::Eof => return Ok(notes),
            _ => {}
        }
    }
}

pub fn read(archive: &mut Archive<'_>, format: Format, request: &Request) -> Result<Rendered, Refusal> {
    let content = archive
        .text("content.xml")?
        .ok_or_else(|| super::office::damaged(format, "it has no content.xml"))?;
    let title = match archive.text("meta.xml")? {
        Some(meta) => first_text(&meta, b"title", format)?,
        None => None,
    };
    let mut rendered = Rendered { format, title, parts: None, shown: None, text: String::new(), cut: false, notes: Vec::new() };
    let mut out = Out::new(request.stop_after);
    if format == Format::Odp {
        let mut count = 0u32;
        walk(&content, format, true, |piece| {
            if matches!(piece, Piece::PageStart { .. }) {
                count += 1;
            }
            true
        })?;
        rendered.parts = Some(count);
        if request.op == Op::Probe {
            return Ok(rendered);
        }
        let (first, last) = range_of(request, count, "slides")?;
        rendered.shown = Some((first, last));
        let (mut n, mut hidden_shown) = (0u32, 0u32);
        let mut slide: (Vec<String>, Vec<String>, Vec<String>, bool) = Default::default();
        walk(&content, format, true, |piece| match piece {
            Piece::PageStart { hidden } => {
                n += 1;
                slide = (Vec::new(), Vec::new(), Vec::new(), hidden);
                n <= last
            }
            Piece::Frame { kind, notes, depth, text } if (first..=last).contains(&n) => {
                if notes {
                    slide.2.push(text);
                } else if kind.as_deref() == Some("title") {
                    slide.0.push(text);
                } else {
                    slide.1.push(format!("{}- {text}", "  ".repeat(depth.saturating_sub(1))));
                }
                true
            }
            Piece::Table(md) if (first..=last).contains(&n) => {
                slide.1.push(md);
                true
            }
            // A notes page's pictures are the slide's own thumbnail.
            Piece::Picture { notes: false, text } if (first..=last).contains(&n) => {
                slide.1.push(text);
                true
            }
            Piece::PageEnd if (first..=last).contains(&n) => {
                let mut heading = format!("## Slide {n}");
                if !slide.0.is_empty() {
                    heading.push_str(&format!(": {}", slide.0.join(" ")));
                }
                if slide.3 {
                    heading.push_str(" (hidden)");
                    hidden_shown += 1;
                }
                if !out.block(&heading) {
                    return false;
                }
                for line in &slide.1 {
                    if !out.line(line) {
                        return false;
                    }
                }
                if !slide.2.is_empty() && !out.line(&format!("Notes: {}", slide.2.join(" "))) {
                    return false;
                }
                true
            }
            _ => true,
        })?;
        if hidden_shown > 0 {
            rendered.notes.push(format!("{hidden_shown} of the slides shown hidden in the presentation"));
        }
    } else {
        if request.first.is_some() || request.last.is_some() {
            return Err(Refusal::Range {
                what: "is an OpenDocument text, which has no fixed pages: read it by offset and limit".to_string(),
            });
        }
        if request.op == Op::Probe {
            return Ok(rendered);
        }
        let mut last_was_item = false;
        let notes = walk(&content, format, false, |piece| {
            let (ok, item) = match piece {
                Piece::Heading(level, text) => (out.block(&format!("{} {text}", "#".repeat(usize::from(level)))), false),
                Piece::Para(text) => (out.block(&text), false),
                Piece::Item(depth, text) => {
                    let line = format!("{}- {text}", "  ".repeat(depth.saturating_sub(1)));
                    (if last_was_item { out.line(&line) } else { out.block(&line) }, true)
                }
                Piece::Table(md) => (out.block(&md), false),
                Piece::Picture { text, .. } => (out.block(&text), false),
                _ => (true, last_was_item),
            };
            last_was_item = item;
            ok
        })?;
        if !notes.is_empty() && !out.cut && out.block("## Notes") {
            for (mark, text) in notes {
                if !out.line(&format!("[^{mark}]: {text}")) {
                    break;
                }
            }
        }
    }
    rendered.text = out.text;
    rendered.cut = out.cut;
    Ok(rendered)
}

#[cfg(test)]
mod tests {
    use super::super::office::tests::{rendered, zip_of};
    use super::super::office::{read_document, Answer, Op, Refusal, Request};

    fn odf(mimetype: &str, body: &str) -> Vec<u8> {
        let content = format!(r#"<office:document-content xmlns:office="o" xmlns:text="t" xmlns:table="tb" xmlns:draw="d" xmlns:presentation="p" xmlns:xlink="x"><office:body>{body}</office:body></office:document-content>"#);
        let meta = br#"<office:document-meta xmlns:office="o" xmlns:dc="dc"><office:meta><dc:title>Field notes</dc:title></office:meta></office:document-meta>"#;
        zip_of(&[("mimetype", mimetype.as_bytes()), ("content.xml", content.as_bytes()), ("meta.xml", meta)])
    }

    #[test]
    fn an_opendocument_text_reads_as_markdown_with_headings_lists_tables_and_notes() {
        let body = concat!(
            r#"<office:text><text:tracked-changes><text:changed-region><text:deletion><text:p>gone</text:p></text:deletion></text:changed-region></text:tracked-changes>"#,
            r#"<text:h text:outline-level="1">Survey</text:h><text:h text:outline-level="2">Sites</text:h>"#,
            r#"<text:p>Two<text:s text:c="2"/>spaces, a <text:a xlink:href="https://example.org">link</text:a>, a note<text:note><text:note-citation>1</text:note-citation><text:note-body><text:p>Measured at dawn.</text:p></text:note-body></text:note>.</text:p>"#,
            r#"<text:list><text:list-item><text:p>one</text:p><text:list><text:list-item><text:p>inner</text:p></text:list-item></text:list></text:list-item><text:list-item><text:p>two</text:p></text:list-item></text:list>"#,
            r#"<office:annotation><text:p>a comment</text:p></office:annotation>"#,
            r#"<table:table><table:table-row><table:table-cell><text:p>Site</text:p></table:table-cell><table:table-cell><text:p>Count</text:p></table:table-cell><table:table-cell table:number-columns-repeated="1000"/></table:table-row><table:table-row table:number-rows-repeated="2"><table:table-cell><text:p>A</text:p></table:table-cell><table:table-cell><text:p>3</text:p></table:table-cell></table:table-row><table:table-row table:number-rows-repeated="1048000"><table:table-cell table:number-columns-repeated="1024"/></table:table-row></table:table>"#,
            r#"</office:text>"#
        );
        let r = rendered(&odf("application/vnd.oasis.opendocument.text", body));
        assert_eq!(r.title.as_deref(), Some("Field notes"));
        assert_eq!(
            r.text,
            "# Survey\n\n## Sites\n\nTwo  spaces, a [link](https://example.org), a note[^1].\n\n- one\n  - inner\n- two\n\n| Site | Count |\n| --- | --- |\n| A | 3 |\n| A | 3 |\n\n## Notes\n[^1]: Measured at dawn.\n"
        );
        let answer = read_document(&odf("application/vnd.oasis.opendocument.text", "<office:text/>"), &Request { op: Op::Read, first: Some(1), last: None, stop_after: 10 });
        assert!(matches!(answer, Answer::Refused(Refusal::Range { ref what }) if what.contains("no fixed pages")), "{answer:?}");
    }

    #[test]
    fn an_opendocument_presentation_reads_its_pages_as_slides_with_titles_and_notes() {
        let page = |name: &str, title: &str, text: &str, notes: &str, hidden: bool| {
            format!(
                r#"<draw:page draw:name="{name}"{}><draw:frame presentation:class="title"><draw:text-box><text:p>{title}</text:p></draw:text-box></draw:frame><draw:frame presentation:class="outline"><draw:text-box><text:list><text:list-item><text:p>{text}</text:p></text:list-item></text:list></draw:text-box></draw:frame><presentation:notes><draw:frame presentation:class="notes"><draw:text-box><text:p>{notes}</text:p></draw:text-box></draw:frame></presentation:notes></draw:page>"#,
                if hidden { r#" presentation:visibility="hidden""# } else { "" }
            )
        };
        let body = format!("<office:presentation>{}{}</office:presentation>", page("p1", "Aims", "Find the cause", "Start here", false), page("p2", "Extra", "Spare", "", true));
        let doc = odf("application/vnd.oasis.opendocument.presentation", &body);
        let r = rendered(&doc);
        assert_eq!(r.parts, Some(2));
        assert_eq!(r.text, "## Slide 1: Aims\n- Find the cause\nNotes: Start here\n\n## Slide 2: Extra (hidden)\n- Spare\n");
        let answer = read_document(&doc, &Request { op: Op::Read, first: Some(2), last: None, stop_after: 1 << 20 });
        let Answer::Read(r) = answer else { panic!("{answer:?}") };
        assert_eq!(r.text, "## Slide 2: Extra (hidden)\n- Spare\n");
        // Its template, whose media type extends the presentation's.
        assert_eq!(rendered(&odf("application/vnd.oasis.opendocument.presentation-template", &body)).parts, Some(2));
    }

    /// A picture is named where it stands, with its description, or its
    /// title when it has none: on a slide as a line of its own, in a text
    /// inside its paragraph; its words never join the paragraph's text.
    #[test]
    fn a_picture_is_named_on_a_slide_and_inside_a_texts_paragraph() {
        let frame = |alt: &str| format!(r#"<draw:frame draw:name="Image1"><draw:image xlink:href="Pictures/1.png"/>{alt}</draw:frame>"#);
        let slide = format!(
            r#"<office:presentation><draw:page draw:name="p1"><draw:frame presentation:class="title"><draw:text-box><text:p>Photos</text:p></draw:text-box></draw:frame>{}{}</draw:page></office:presentation>"#,
            frame("<svg:title>Map</svg:title><svg:desc>A map of the  sites &amp; roads</svg:desc>"),
            frame("")
        );
        let r = rendered(&odf("application/vnd.oasis.opendocument.presentation", &slide));
        assert_eq!(r.text, "## Slide 1: Photos\n[picture: A map of the sites & roads]\n[picture]\n");
        let text = format!("<office:text><text:p>Before {} after</text:p>{}</office:text>", frame("<svg:title>A chart</svg:title>"), frame(""));
        let r = rendered(&odf("application/vnd.oasis.opendocument.text", &text));
        assert_eq!(r.text, "Before  [picture: A chart]  after\n\n[picture]\n");
    }

    /// A text template is read as the text it extends: its media type
    /// begins with the text's.
    #[test]
    fn an_opendocument_text_template_reads_as_a_text() {
        let r = rendered(&odf("application/vnd.oasis.opendocument.text-template", "<office:text><text:p>A template</text:p></office:text>"));
        assert_eq!(r.text, "A template\n");
        assert_eq!(r.title.as_deref(), Some("Field notes"));
    }
}
