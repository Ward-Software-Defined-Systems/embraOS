//! Word documents (.docx, .docm, .dotx): the main part read as Markdown.
//!
//! A heading is a paragraph whose style, or a style it is based on, has an
//! outline level or is named "heading N" or "Title" (style ids are written
//! in the language of the Word that made the file, the names are not); a
//! list item is a paragraph with numbering, a bullet or a number by its
//! level's format; a table is a Markdown table, a merged cell written
//! across the columns it spans. Deleted text (`w:delText`), a field's code
//! (`w:instrText`) and a drawing's fallback (`mc:Fallback`, which repeats
//! the text of its choice) are not read. Footnotes and endnotes follow the
//! text, each where its mark is.

use std::collections::HashMap;

use quick_xml::events::Event;

use super::office::{attr, local, main_part, markdown_table, prefixed_attr, reference, Archive, Out, Rendered, Refusal, Request, Xml};
use super::Format;

const F: Format = Format::Docx;

/// Heading levels by style id, followed through `basedOn`.
fn heading_styles(xml: &str) -> Result<HashMap<String, u8>, Refusal> {
    struct Style {
        name: String,
        based_on: Option<String>,
        outline: Option<u8>,
    }
    let mut styles: HashMap<String, Style> = HashMap::new();
    let mut x = Xml::new(xml, F);
    let mut current: Option<String> = None;
    loop {
        match x.next()? {
            Event::Start(e) if local(e.name().as_ref()) == b"style" => {
                if let Some(id) = attr(&e, b"styleId") {
                    styles.insert(id.clone(), Style { name: String::new(), based_on: None, outline: None });
                    current = Some(id);
                }
            }
            Event::End(e) if local(e.name().as_ref()) == b"style" => current = None,
            Event::Empty(e) | Event::Start(e) if current.is_some() => {
                let id = current.clone().unwrap_or_default();
                let style = styles.get_mut(&id).expect("the style just opened");
                match local(e.name().as_ref()) {
                    b"name" => style.name = attr(&e, b"val").unwrap_or_default(),
                    b"basedOn" => style.based_on = attr(&e, b"val"),
                    b"outlineLvl" => style.outline = attr(&e, b"val").and_then(|v| v.parse::<u8>().ok()),
                    _ => {}
                }
            }
            Event::Eof => break,
            _ => {}
        }
    }
    let level_of = |s: &Style| -> Option<u8> {
        if let Some(o) = s.outline
            && o < 9
        {
            return Some(o + 1);
        }
        let name = s.name.to_ascii_lowercase();
        if name == "title" {
            return Some(1);
        }
        name.strip_prefix("heading ").and_then(|n| n.trim().parse::<u8>().ok()).filter(|n| (1..=9).contains(n))
    };
    let mut levels = HashMap::new();
    for id in styles.keys() {
        let mut at = id.clone();
        for _ in 0..16 {
            let Some(style) = styles.get(&at) else { break };
            if let Some(level) = level_of(style) {
                levels.insert(id.clone(), level.min(6));
                break;
            }
            match &style.based_on {
                Some(next) => at = next.clone(),
                None => break,
            }
        }
    }
    Ok(levels)
}

/// Whether a list's level is written with a bullet, by (numId, level).
fn bullets(xml: &str) -> Result<HashMap<(String, u32), bool>, Refusal> {
    let mut abstract_levels: HashMap<(String, u32), bool> = HashMap::new();
    let mut num_to_abstract: HashMap<String, String> = HashMap::new();
    let mut x = Xml::new(xml, F);
    let (mut abstract_id, mut level, mut num_id): (Option<String>, Option<u32>, Option<String>) = (None, None, None);
    loop {
        match x.next()? {
            Event::Start(e) => match local(e.name().as_ref()) {
                b"abstractNum" => abstract_id = attr(&e, b"abstractNumId"),
                b"lvl" => level = attr(&e, b"ilvl").and_then(|v| v.parse().ok()),
                b"num" => num_id = attr(&e, b"numId"),
                _ => {}
            },
            Event::Empty(e) => match local(e.name().as_ref()) {
                b"numFmt" => {
                    if let (Some(a), Some(l)) = (&abstract_id, level) {
                        abstract_levels.insert((a.clone(), l), attr(&e, b"val").as_deref() == Some("bullet"));
                    }
                }
                b"abstractNumId" => {
                    if let (Some(n), Some(a)) = (&num_id, attr(&e, b"val")) {
                        num_to_abstract.insert(n.clone(), a);
                    }
                }
                _ => {}
            },
            Event::End(e) => match local(e.name().as_ref()) {
                b"abstractNum" => abstract_id = None,
                b"lvl" => level = None,
                b"num" => num_id = None,
                _ => {}
            },
            Event::Eof => break,
            _ => {}
        }
    }
    let mut out = HashMap::new();
    for (num, abs) in &num_to_abstract {
        for ((a, l), bullet) in &abstract_levels {
            if a == abs {
                out.insert((num.clone(), *l), *bullet);
            }
        }
    }
    Ok(out)
}

/// A relationship file's targets by id.
pub(crate) fn relationships(xml: &str, format: Format) -> Result<HashMap<String, String>, Refusal> {
    let mut map = HashMap::new();
    let mut x = Xml::new(xml, format);
    loop {
        match x.next()? {
            Event::Empty(e) | Event::Start(e) if local(e.name().as_ref()) == b"Relationship" => {
                if let (Some(id), Some(target)) = (attr(&e, b"Id"), attr(&e, b"Target")) {
                    map.insert(id, target);
                }
            }
            Event::Eof => return Ok(map),
            _ => {}
        }
    }
}

/// A paragraph being read.
#[derive(Default)]
struct Para {
    text: String,
    style: Option<String>,
    outline: Option<u8>,
    num: Option<(String, u32)>,
    /// Where an open hyperlink's text began, and its target.
    links: Vec<(usize, Option<String>)>,
}

/// A table being read: its rows, the row and the cell open.
#[derive(Default)]
struct Table {
    rows: Vec<Vec<String>>,
    span: usize,
    cell: Option<String>,
}

struct Walk<'s> {
    headings: &'s HashMap<String, u8>,
    bullets: &'s HashMap<(String, u32), bool>,
    links: &'s HashMap<String, String>,
}

impl Walk<'_> {
    /// A paragraph as Markdown, or none for an empty one.
    fn render(&self, p: &Para) -> Option<(String, bool)> {
        let text = p.text.trim();
        if text.is_empty() {
            return None;
        }
        let level = p.outline.or_else(|| p.style.as_ref().and_then(|s| self.headings.get(s).copied()));
        if let Some(level) = level {
            return Some((format!("{} {}", "#".repeat(usize::from(level.min(6))), text), false));
        }
        if let Some((num, lvl)) = &p.num
            && num != "0"
        {
            let bullet = self.bullets.get(&(num.clone(), *lvl)).copied().unwrap_or(true);
            let indent = "  ".repeat(*lvl as usize);
            return Some((format!("{indent}{} {text}", if bullet { "-" } else { "1." }), true));
        }
        Some((text.to_string(), false))
    }
}

/// The notes of a part of footnotes or endnotes, by id, separators left out.
fn notes(xml: &str, element: &[u8]) -> Result<Vec<(String, String)>, Refusal> {
    let mut out = Vec::new();
    let mut x = Xml::new(xml, F);
    let mut current: Option<(String, String)> = None;
    let mut in_text = false;
    loop {
        match x.next()? {
            Event::Start(e) if local(e.name().as_ref()) == element => {
                let kind = attr(&e, b"type").unwrap_or_default();
                current = (kind.is_empty() || kind == "normal").then(|| (attr(&e, b"id").unwrap_or_default(), String::new()));
            }
            Event::End(e) if local(e.name().as_ref()) == element => {
                if let Some((id, text)) = current.take() {
                    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
                    if !text.is_empty() {
                        out.push((id, text));
                    }
                }
            }
            Event::Start(e) => match local(e.name().as_ref()) {
                b"t" => in_text = true,
                b"delText" | b"instrText" | b"Fallback" => x.skip()?,
                _ => {}
            },
            Event::End(e) if local(e.name().as_ref()) == b"t" => in_text = false,
            Event::End(e) if local(e.name().as_ref()) == b"p" => {
                if let Some((_, text)) = current.as_mut() {
                    text.push(' ');
                }
            }
            Event::Text(t) if in_text => {
                if let Some((_, text)) = current.as_mut() {
                    text.push_str(&t.xml10_content());
                }
            }
            Event::GeneralRef(r) if in_text => {
                if let Some((_, text)) = current.as_mut() {
                    text.push_str(&reference(&r));
                }
            }
            Event::Eof => return Ok(out),
            _ => {}
        }
    }
}

pub fn read(archive: &mut Archive<'_>, types: &str, request: &Request) -> Result<Rendered, Refusal> {
    if request.first.is_some() || request.last.is_some() {
        return Err(Refusal::Range {
            what: "is a Word document, which has no fixed pages: read it by offset and limit".to_string(),
        });
    }
    let main = main_part(types, F).unwrap_or_else(|| "word/document.xml".to_string());
    let document = archive
        .text(&main)?
        .ok_or_else(|| super::office::damaged(F, format!("it has no main part ({main})")))?;
    let mut rendered = Rendered { format: F, title: None, parts: None, shown: None, text: String::new(), cut: false, notes: Vec::new() };
    if request.op == super::office::Op::Probe {
        return Ok(rendered);
    }
    let dir = main.rsplit_once('/').map(|(d, _)| d.to_string()).unwrap_or_default();
    let file = main.rsplit_once('/').map(|(_, f)| f.to_string()).unwrap_or(main.clone());
    let headings = match archive.text(&format!("{dir}/styles.xml"))? {
        Some(xml) => heading_styles(&xml)?,
        None => HashMap::new(),
    };
    let bullets = match archive.text(&format!("{dir}/numbering.xml"))? {
        Some(xml) => bullets(&xml)?,
        None => HashMap::new(),
    };
    let links = match archive.text(&format!("{dir}/_rels/{file}.rels"))? {
        Some(xml) => relationships(&xml, F)?,
        None => HashMap::new(),
    };
    let walk = Walk { headings: &headings, bullets: &bullets, links: &links };
    let mut out = Out::new(request.stop_after);
    walk_body(&walk, &document, &mut out)?;

    // Footnotes and endnotes, after the text.
    for (part, element, mark, heading) in [("footnotes.xml", &b"footnote"[..], "", "Footnotes"), ("endnotes.xml", &b"endnote"[..], "e", "Endnotes")] {
        if out.cut {
            break;
        }
        if let Some(xml) = archive.text(&format!("{dir}/{part}"))? {
            let list = notes(&xml, element)?;
            if !list.is_empty() && out.block(&format!("## {heading}")) {
                for (id, text) in list {
                    if !out.line(&format!("[^{mark}{id}]: {text}")) {
                        break;
                    }
                }
            }
        }
    }
    rendered.text = out.text;
    rendered.cut = out.cut;
    Ok(rendered)
}

fn walk_body(walk: &Walk<'_>, document: &str, out: &mut Out) -> Result<(), Refusal> {
    let mut x = Xml::new(document, F);
    let mut para: Option<Para> = None;
    let mut tables: Vec<Table> = Vec::new();
    let (mut in_text, mut in_ppr, mut in_tcpr) = (false, false, false);
    let mut last_was_item = false;
    loop {
        let event = x.next()?;
        match event {
            Event::Start(ref e) | Event::Empty(ref e) => {
                let empty = matches!(event, Event::Empty(_));
                match local(e.name().as_ref()) {
                    b"p" if !empty => para = Some(Para::default()),
                    b"pPr" if !empty => in_ppr = true,
                    b"tcPr" if !empty => in_tcpr = true,
                    b"pStyle" if in_ppr => {
                        if let Some(p) = para.as_mut() {
                            p.style = attr(e, b"val");
                        }
                    }
                    b"outlineLvl" if in_ppr => {
                        if let Some(p) = para.as_mut() {
                            p.outline = attr(e, b"val").and_then(|v| v.parse::<u8>().ok()).filter(|v| *v < 9).map(|v| v + 1);
                        }
                    }
                    b"ilvl" if in_ppr => {
                        if let Some(p) = para.as_mut() {
                            let level = attr(e, b"val").and_then(|v| v.parse().ok()).unwrap_or(0);
                            let num = p.num.take().map(|(n, _)| n).unwrap_or_default();
                            p.num = Some((num, level));
                        }
                    }
                    b"numId" if in_ppr => {
                        if let Some(p) = para.as_mut() {
                            let level = p.num.take().map(|(_, l)| l).unwrap_or(0);
                            p.num = Some((attr(e, b"val").unwrap_or_default(), level));
                        }
                    }
                    b"gridSpan" if in_tcpr => {
                        if let Some(t) = tables.last_mut() {
                            t.span = attr(e, b"val").and_then(|v| v.parse().ok()).unwrap_or(1).clamp(1, 64);
                        }
                    }
                    b"t" if !empty => in_text = true,
                    b"tab" if !in_ppr => {
                        if let Some(p) = para.as_mut() {
                            p.text.push('\t');
                        }
                    }
                    b"br" | b"cr" => {
                        if let Some(p) = para.as_mut() {
                            p.text.push('\n');
                        }
                    }
                    b"noBreakHyphen" | b"softHyphen" => {
                        if let Some(p) = para.as_mut() {
                            p.text.push('-');
                        }
                    }
                    b"footnoteReference" | b"endnoteReference" => {
                        if let Some(p) = para.as_mut() {
                            let mark = if local(e.name().as_ref()) == b"endnoteReference" { "e" } else { "" };
                            p.text.push_str(&format!("[^{mark}{}]", attr(e, b"id").unwrap_or_default()));
                        }
                    }
                    b"hyperlink" if !empty => {
                        if let Some(p) = para.as_mut() {
                            let target = prefixed_attr(e, b"id").and_then(|id| walk.links.get(&id).cloned());
                            let start = p.text.len();
                            p.links.push((start, target));
                        }
                    }
                    b"docPr" => {
                        if let Some(p) = para.as_mut() {
                            let alt = attr(e, b"descr").unwrap_or_default();
                            let alt = alt.split_whitespace().collect::<Vec<_>>().join(" ");
                            if alt.is_empty() {
                                p.text.push_str(" [picture] ");
                            } else {
                                p.text.push_str(&format!(" [picture: {alt}] "));
                            }
                        }
                    }
                    b"delText" | b"instrText" | b"Fallback" if !empty => x.skip()?,
                    b"tbl" if !empty => tables.push(Table::default()),
                    b"tr" if !empty => {
                        if let Some(t) = tables.last_mut() {
                            t.rows.push(Vec::new());
                        }
                    }
                    b"tc" if !empty => {
                        if let Some(t) = tables.last_mut() {
                            t.cell = Some(String::new());
                            t.span = 1;
                        }
                    }
                    _ => {}
                }
            }
            Event::End(ref e) => match local(e.name().as_ref()) {
                b"pPr" => in_ppr = false,
                b"tcPr" => in_tcpr = false,
                b"t" => in_text = false,
                b"hyperlink" => {
                    if let Some(p) = para.as_mut()
                        && let Some((start, target)) = p.links.pop()
                        && let Some(target) = target
                        && p.text.len() > start
                    {
                        p.text.insert(start, '[');
                        p.text.push_str(&format!("]({target})"));
                    }
                }
                b"p" => {
                    let Some(p) = para.take() else { continue };
                    if let Some(t) = tables.last_mut() {
                        if let Some(cell) = t.cell.as_mut() {
                            let text = p.text.trim();
                            if !text.is_empty() {
                                if !cell.is_empty() {
                                    cell.push('\n');
                                }
                                cell.push_str(text);
                            }
                        }
                    } else if let Some((md, item)) = walk.render(&p) {
                        let ok = if item && last_was_item { out.line(&md) } else { out.block(&md) };
                        last_was_item = item;
                        if !ok {
                            return Ok(());
                        }
                    }
                }
                b"tc" => {
                    if let Some(t) = tables.last_mut()
                        && let Some(cell) = t.cell.take()
                    {
                        let span = t.span.max(1);
                        if let Some(row) = t.rows.last_mut() {
                            row.push(cell);
                            for _ in 1..span {
                                row.push(String::new());
                            }
                        }
                    }
                }
                b"tbl" => {
                    let Some(table) = tables.pop() else { continue };
                    if let Some(outer) = tables.last_mut() {
                        // A table in a cell: its text joins the cell.
                        if let Some(cell) = outer.cell.as_mut() {
                            for row in &table.rows {
                                let line = row.iter().map(|c| c.trim()).filter(|c| !c.is_empty()).collect::<Vec<_>>().join("; ");
                                if !line.is_empty() {
                                    if !cell.is_empty() {
                                        cell.push('\n');
                                    }
                                    cell.push_str(&line);
                                }
                            }
                        }
                    } else {
                        last_was_item = false;
                        let md = markdown_table(&table.rows);
                        if !md.is_empty() && !out.block(&md) {
                            return Ok(());
                        }
                    }
                }
                _ => {}
            },
            Event::Text(t) if in_text => {
                if let Some(p) = para.as_mut() {
                    p.text.push_str(&t.xml10_content());
                }
            }
            Event::GeneralRef(r) if in_text => {
                if let Some(p) = para.as_mut() {
                    p.text.push_str(&reference(&r));
                }
            }
            Event::Eof => return Ok(()),
            _ => {}
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::super::office::tests::{rendered, zip_of};
    use super::super::office::{read_document, Answer, Op, Refusal, Request};

    pub(crate) const TYPES: &[u8] = br#"<?xml version="1.0"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/></Types>"#;
    const STYLES: &[u8] = br#"<w:styles xmlns:w="w"><w:style w:styleId="berschrift1"><w:name w:val="heading 1"/></w:style><w:style w:styleId="Titel"><w:name w:val="Title"/></w:style><w:style w:styleId="Mine"><w:name w:val="My style"/><w:basedOn w:val="berschrift1"/></w:style><w:style w:styleId="Deep"><w:name w:val="deep"/><w:pPr><w:outlineLvl w:val="2"/></w:pPr></w:style></w:styles>"#;
    const NUMBERING: &[u8] = br#"<w:numbering xmlns:w="w"><w:abstractNum w:abstractNumId="0"><w:lvl w:ilvl="0"><w:numFmt w:val="bullet"/></w:lvl></w:abstractNum><w:abstractNum w:abstractNumId="1"><w:lvl w:ilvl="0"><w:numFmt w:val="decimal"/></w:lvl></w:abstractNum><w:num w:numId="5"><w:abstractNumId w:val="0"/></w:num><w:num w:numId="6"><w:abstractNumId w:val="1"/></w:num></w:numbering>"#;
    const RELS: &[u8] = br#"<Relationships><Relationship Id="rId9" Type="hyperlink" Target="https://example.org/paper" TargetMode="External"/></Relationships>"#;
    const FOOTNOTES: &[u8] = br#"<w:footnotes xmlns:w="w"><w:footnote w:type="separator" w:id="-1"><w:p><w:r><w:t>---</w:t></w:r></w:p></w:footnote><w:footnote w:id="1"><w:p><w:r><w:t>A source, page 4.</w:t></w:r></w:p></w:footnote></w:footnotes>"#;
    const CORE: &[u8] = br#"<cp:coreProperties xmlns:cp="c" xmlns:dc="d"><dc:title>A Study &amp; Its Results</dc:title></cp:coreProperties>"#;

    fn p(style: &str, text: &str) -> String {
        let ppr = if style.is_empty() { String::new() } else { format!(r#"<w:pPr><w:pStyle w:val="{style}"/></w:pPr>"#) };
        format!(r#"<w:p>{ppr}<w:r><w:t xml:space="preserve">{text}</w:t></w:r></w:p>"#)
    }

    pub(crate) fn docx(body: &str) -> Vec<u8> {
        let document = format!(r#"<?xml version="1.0"?><w:document xmlns:w="w" xmlns:r="r" xmlns:mc="mc" xmlns:wp="wp"><w:body>{body}</w:body></w:document>"#);
        zip_of(&[
            ("[Content_Types].xml", TYPES),
            ("word/document.xml", document.as_bytes()),
            ("word/styles.xml", STYLES),
            ("word/numbering.xml", NUMBERING),
            ("word/_rels/document.xml.rels", RELS),
            ("word/footnotes.xml", FOOTNOTES),
            ("docProps/core.xml", CORE),
        ])
    }

    #[test]
    fn a_word_document_reads_as_markdown_with_its_headings_lists_tables_links_and_notes() {
        let item = |num: &str, text: &str| format!(r#"<w:p><w:pPr><w:numPr><w:ilvl w:val="0"/><w:numId w:val="{num}"/></w:numPr></w:pPr><w:r><w:t>{text}</w:t></w:r></w:p>"#);
        let body = [
            p("Titel", "The Title"),
            p("berschrift1", "Introduction"),
            p("", "Plain text with an ampersand &amp; a mark<w:r><w:footnoteReference w:id=\"1\"/></w:r>."),
            p("Mine", "Based on a heading"),
            p("Deep", "Outline level three"),
            item("5", "a bullet"),
            item("5", "another"),
            item("6", "a number"),
            r#"<w:p><w:hyperlink r:id="rId9"><w:r><w:t>the paper</w:t></w:r></w:hyperlink></w:p>"#.to_string(),
            r#"<w:p><w:r><w:t>kept</w:t></w:r><w:del><w:r><w:delText>deleted</w:delText></w:r></w:del><w:r><w:instrText>PAGE</w:instrText></w:r></w:p>"#.to_string(),
            r#"<w:p><mc:AlternateContent><mc:Choice><w:r><w:t>boxed</w:t></w:r></mc:Choice><mc:Fallback><w:r><w:t>boxed twice</w:t></w:r></mc:Fallback></mc:AlternateContent></w:p>"#.to_string(),
            r#"<w:tbl><w:tr><w:tc><w:p><w:r><w:t>Name</w:t></w:r></w:p></w:tc><w:tc><w:p><w:r><w:t>Value</w:t></w:r></w:p></w:tc><w:tc><w:p><w:r><w:t>Unit</w:t></w:r></w:p></w:tc></w:tr><w:tr><w:tc><w:tcPr><w:gridSpan w:val="2"/></w:tcPr><w:p><w:r><w:t>merged a|b</w:t></w:r></w:p></w:tc><w:tc><w:p><w:r><w:t>mm</w:t></w:r></w:p></w:tc></w:tr></w:tbl>"#.to_string(),
            r#"<w:p><w:r><w:drawing><wp:inline><wp:docPr id="1" descr="A chart of results"/></wp:inline></w:drawing></w:r></w:p>"#.to_string(),
        ]
        .concat();
        let r = rendered(&docx(&body));
        assert_eq!(r.title.as_deref(), Some("A Study & Its Results"));
        assert_eq!(r.parts, None);
        assert!(!r.cut);
        assert_eq!(
            r.text,
            "# The Title\n\n# Introduction\n\nPlain text with an ampersand & a mark[^1].\n\n# Based on a heading\n\n### Outline level three\n\n- a bullet\n- another\n1. a number\n\n[the paper](https://example.org/paper)\n\nkept\n\nboxed\n\n| Name | Value | Unit |\n| --- | --- | --- |\n| merged a\\|b |  | mm |\n\n[picture: A chart of results]\n\n## Footnotes\n[^1]: A source, page 4.\n"
        );
    }

    #[test]
    fn a_word_document_takes_no_range_of_pages_and_is_cut_at_its_bound() {
        let doc = docx(&p("", "text"));
        let answer = read_document(&doc, &Request { op: Op::Read, first: Some(2), last: None, stop_after: 100 });
        assert!(matches!(answer, Answer::Refused(Refusal::Range { ref what }) if what.contains("no fixed pages")), "{answer:?}");
        let long = (0..200).map(|i| p("", &format!("paragraph {i}"))).collect::<String>();
        let answer = read_document(&docx(&long), &Request { op: Op::Read, first: None, last: None, stop_after: 64 });
        let Answer::Read(r) = answer else { panic!("{answer:?}") };
        assert!(r.cut);
        assert_eq!(r.text.len(), 64);
        assert!(r.text.starts_with("paragraph 0\n\nparagraph 1\n\n"));
    }
}
