//! PowerPoint presentations (.pptx, .pptm, .ppsx, .potx): the slides in the
//! presentation's own order (`p:sldIdLst`, through its relationships, never
//! by the parts' names), each as `## Slide n: <title>` with its text, its
//! tables and its speaker notes.

use quick_xml::events::Event;

use super::docx::relationships;
use super::office::{attr, local, main_part, markdown_table, prefixed_attr, range_of, reference, Archive, Op, Out, Rendered, Refusal, Request, Xml};
use super::Format;

const F: Format = Format::Pptx;

/// The slides' parts in the presentation's order.
fn slide_parts(archive: &mut Archive<'_>, main: &str) -> Result<Vec<String>, Refusal> {
    let presentation = archive.text(main)?.ok_or_else(|| super::office::damaged(F, format!("it has no main part ({main})")))?;
    let (dir, file) = main.rsplit_once('/').unwrap_or(("", main));
    let rels = match archive.text(&format!("{dir}/_rels/{file}.rels"))? {
        Some(xml) => relationships(&xml, F)?,
        None => Default::default(),
    };
    let mut parts = Vec::new();
    let mut x = Xml::new(&presentation, F);
    let mut in_list = false;
    loop {
        match x.next()? {
            Event::Start(e) if local(e.name().as_ref()) == b"sldIdLst" => in_list = true,
            Event::End(e) if local(e.name().as_ref()) == b"sldIdLst" => in_list = false,
            Event::Empty(e) | Event::Start(e) if in_list && local(e.name().as_ref()) == b"sldId" => {
                if let Some(target) = prefixed_attr(&e, b"id").and_then(|id| rels.get(&id).cloned()) {
                    parts.push(resolve(dir, &target));
                }
            }
            Event::Eof => return Ok(parts),
            _ => {}
        }
    }
}

/// A relationship's target from the directory of the part that names it.
fn resolve(dir: &str, target: &str) -> String {
    if let Some(abs) = target.strip_prefix('/') {
        return abs.to_string();
    }
    let mut parts: Vec<&str> = if dir.is_empty() { Vec::new() } else { dir.split('/').collect() };
    for piece in target.split('/') {
        match piece {
            ".." => {
                parts.pop();
            }
            "." | "" => {}
            p => parts.push(p),
        }
    }
    parts.join("/")
}

/// What a slide says: its title, its other paragraphs (with their levels),
/// its tables, and whether it is hidden.
#[derive(Default)]
struct Slide {
    title: Vec<String>,
    lines: Vec<String>,
    hidden: bool,
}

fn slide_text(xml: &str, notes: bool) -> Result<Slide, Refusal> {
    let mut slide = Slide::default();
    let mut x = Xml::new(xml, F);
    // The placeholder kind of the shape open, the paragraph and its level.
    let mut kind: Option<String> = None;
    let mut para: Option<(String, u32)> = None;
    let mut in_text = false;
    let mut table: Option<Vec<Vec<String>>> = None;
    let mut cell: Option<String> = None;
    // A picture open (`p:pic`), and its description when its `cNvPr` gives
    // one: named on the slide as the DOCX reader names one, so a slide of
    // pictures does not read as an empty slide.
    let mut picture: Option<Option<String>> = None;
    loop {
        let event = x.next()?;
        match event {
            Event::Start(ref e) | Event::Empty(ref e) => {
                let empty = matches!(event, Event::Empty(_));
                match local(e.name().as_ref()) {
                    b"sld" if attr(e, b"show").as_deref() == Some("0") => slide.hidden = true,
                    b"sp" if !empty => kind = None,
                    b"ph" => kind = Some(attr(e, b"type").unwrap_or_else(|| "body".to_string())),
                    b"p" if !empty => para = Some((String::new(), 0)),
                    b"pPr" => {
                        if let Some(p) = para.as_mut() {
                            p.1 = attr(e, b"lvl").and_then(|v| v.parse().ok()).unwrap_or(0).min(8);
                        }
                    }
                    b"t" if !empty => in_text = true,
                    b"br" => {
                        if let Some(p) = para.as_mut() {
                            p.0.push('\n');
                        }
                    }
                    b"tbl" if !empty => table = Some(Vec::new()),
                    b"tr" if !empty => {
                        if let Some(t) = table.as_mut() {
                            t.push(Vec::new());
                        }
                    }
                    b"tc" if !empty => cell = Some(String::new()),
                    b"pic" if !empty => picture = Some(None),
                    b"cNvPr" => {
                        if let Some(alt) = picture.as_mut() {
                            let descr = attr(e, b"descr").unwrap_or_default();
                            let descr = descr.split_whitespace().collect::<Vec<_>>().join(" ");
                            *alt = (!descr.is_empty()).then_some(descr);
                        }
                    }
                    _ => {}
                }
            }
            Event::End(ref e) => match local(e.name().as_ref()) {
                b"t" => in_text = false,
                b"pic" => {
                    // A notes page's pictures are the slide's own thumbnail.
                    if let Some(alt) = picture.take()
                        && !notes
                    {
                        slide.lines.push(match alt {
                            Some(alt) => format!("[picture: {alt}]"),
                            None => "[picture]".to_string(),
                        });
                    }
                }
                b"sp" => kind = None,
                b"p" => {
                    let Some((text, level)) = para.take() else { continue };
                    let text = text.trim().to_string();
                    if text.is_empty() {
                        continue;
                    }
                    if let Some(c) = cell.as_mut() {
                        if !c.is_empty() {
                            c.push('\n');
                        }
                        c.push_str(&text);
                    } else if notes {
                        // A notes page carries the slide's picture and its
                        // number beside the notes; the body is the notes.
                        if kind.as_deref() == Some("body") {
                            slide.lines.push(text);
                        }
                    } else if matches!(kind.as_deref(), Some("title") | Some("ctrTitle")) {
                        slide.title.push(text);
                    } else if !matches!(kind.as_deref(), Some("sldNum") | Some("dt") | Some("ftr")) {
                        slide.lines.push(format!("{}- {text}", "  ".repeat(level as usize)));
                    }
                }
                b"tc" => {
                    if let (Some(t), Some(c)) = (table.as_mut(), cell.take())
                        && let Some(row) = t.last_mut()
                    {
                        row.push(c);
                    }
                }
                b"tbl" => {
                    if let Some(t) = table.take() {
                        let md = markdown_table(&t);
                        if !md.is_empty() {
                            slide.lines.push(md);
                        }
                    }
                }
                _ => {}
            },
            Event::Text(t) if in_text => {
                if let Some(p) = para.as_mut() {
                    p.0.push_str(&t.xml10_content());
                }
            }
            Event::GeneralRef(r) if in_text => {
                if let Some(p) = para.as_mut() {
                    p.0.push_str(&reference(&r));
                }
            }
            Event::Eof => return Ok(slide),
            _ => {}
        }
    }
}

pub fn read(archive: &mut Archive<'_>, types: &str, request: &Request) -> Result<Rendered, Refusal> {
    let main = main_part(types, F).unwrap_or_else(|| "ppt/presentation.xml".to_string());
    let slides = slide_parts(archive, &main)?;
    let count = u32::try_from(slides.len()).unwrap_or(u32::MAX);
    let mut rendered = Rendered { format: F, title: None, parts: Some(count), shown: None, text: String::new(), cut: false, notes: Vec::new() };
    if request.op == Op::Probe {
        return Ok(rendered);
    }
    let (first, last) = range_of(request, count, "slides")?;
    rendered.shown = Some((first, last));
    let mut out = Out::new(request.stop_after);
    let mut hidden = 0;
    for n in first..=last {
        let part = &slides[(n - 1) as usize];
        let Some(xml) = archive.text(part)? else {
            out.block(&format!("## Slide {n}\n\n(its part, {part}, is not in the file)"));
            continue;
        };
        let slide = slide_text(&xml, false)?;
        let mut heading = format!("## Slide {n}");
        if !slide.title.is_empty() {
            heading.push_str(&format!(": {}", slide.title.join(" ").replace('\n', " ")));
        }
        if slide.hidden {
            heading.push_str(" (hidden)");
            hidden += 1;
        }
        if !out.block(&heading) {
            break;
        }
        let mut full = false;
        for line in &slide.lines {
            if !out.line(line) {
                full = true;
                break;
            }
        }
        if full {
            break;
        }
        // The speaker notes, through the slide's relationships.
        let (dir, file) = part.rsplit_once('/').unwrap_or(("", part.as_str()));
        if let Some(rels) = archive.text(&format!("{dir}/_rels/{file}.rels"))? {
            let notes_part = {
                let mut found = None;
                let mut x = Xml::new(&rels, F);
                loop {
                    match x.next()? {
                        Event::Empty(e) | Event::Start(e) if local(e.name().as_ref()) == b"Relationship" => {
                            if attr(&e, b"Type").is_some_and(|t| t.ends_with("/notesSlide")) {
                                found = attr(&e, b"Target").map(|t| resolve(dir, &t));
                            }
                        }
                        Event::Eof => break,
                        _ => {}
                    }
                }
                found
            };
            if let Some(notes_part) = notes_part
                && let Some(xml) = archive.text(&notes_part)?
            {
                let notes = slide_text(&xml, true)?;
                if !notes.lines.is_empty() && !out.line(&format!("Notes: {}", notes.lines.join(" ").replace('\n', " "))) {
                    break;
                }
            }
        }
    }
    if hidden > 0 {
        rendered.notes.push(format!("{hidden} of the slides shown hidden in the presentation"));
    }
    rendered.text = out.text;
    rendered.cut = out.cut;
    Ok(rendered)
}

#[cfg(test)]
mod tests {
    use super::super::office::tests::{rendered, zip_of};
    use super::super::office::{read_document, Answer, Op, Refusal, Request};
    use super::resolve;

    const TYPES: &[u8] = br#"<Types><Override PartName="/ppt/presentation.xml" ContentType="application/vnd.openxmlformats-officedocument.presentationml.presentation.main+xml"/></Types>"#;

    fn slide(title: &str, body: &[(&str, u32)], hidden: bool) -> String {
        let paras: String = body
            .iter()
            .map(|(t, lvl)| format!(r#"<a:p><a:pPr lvl="{lvl}"/><a:r><a:t>{t}</a:t></a:r></a:p>"#))
            .collect();
        format!(
            r#"<p:sld xmlns:p="p" xmlns:a="a"{}><p:cSld><p:spTree><p:sp><p:nvSpPr><p:nvPr><p:ph type="title"/></p:nvPr></p:nvSpPr><p:txBody><a:p><a:r><a:t>{title}</a:t></a:r></a:p></p:txBody></p:sp><p:sp><p:nvSpPr><p:nvPr><p:ph idx="1"/></p:nvPr></p:nvSpPr><p:txBody>{paras}</p:txBody></p:sp></p:spTree></p:cSld></p:sld>"#,
            if hidden { r#" show="0""# } else { "" }
        )
    }

    /// Three slides whose parts are named against their order.
    fn pptx() -> Vec<u8> {
        let presentation = br#"<p:presentation xmlns:p="p" xmlns:r="r"><p:sldIdLst><p:sldId id="256" r:id="rId3"/><p:sldId id="257" r:id="rId2"/><p:sldId id="258" r:id="rId4"/></p:sldIdLst></p:presentation>"#;
        let rels = br#"<Relationships><Relationship Id="rId2" Target="slides/slide1.xml"/><Relationship Id="rId3" Target="slides/slide2.xml"/><Relationship Id="rId4" Target="slides/slide3.xml"/></Relationships>"#;
        let s1 = slide("Methods", &[("Sampled 40 sites", 0), ("by hand", 1)], false);
        let s2 = slide("Opening", &[("Why it matters", 0)], false);
        let s3 = slide("Backup", &[("Spare", 0)], true);
        let s2_rels = br#"<Relationships><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/notesSlide" Target="../notesSlides/notesSlide7.xml"/></Relationships>"#;
        let notes = br#"<p:notes xmlns:p="p" xmlns:a="a"><p:cSld><p:spTree><p:sp><p:nvSpPr><p:nvPr><p:ph type="sldImg"/></p:nvPr></p:nvSpPr></p:sp><p:sp><p:nvSpPr><p:nvPr><p:ph type="body" idx="1"/></p:nvPr></p:nvSpPr><p:txBody><a:p><a:r><a:t>Say this slowly.</a:t></a:r></a:p></p:txBody></p:sp><p:sp><p:nvSpPr><p:nvPr><p:ph type="sldNum"/></p:nvPr></p:nvSpPr><p:txBody><a:p><a:r><a:t>2</a:t></a:r></a:p></p:txBody></p:sp></p:spTree></p:cSld></p:notes>"#;
        zip_of(&[
            ("[Content_Types].xml", TYPES),
            ("ppt/presentation.xml", presentation),
            ("ppt/_rels/presentation.xml.rels", rels),
            ("ppt/slides/slide1.xml", s1.as_bytes()),
            ("ppt/slides/slide2.xml", s2.as_bytes()),
            ("ppt/slides/slide3.xml", s3.as_bytes()),
            ("ppt/slides/_rels/slide2.xml.rels", s2_rels),
            ("ppt/notesSlides/notesSlide7.xml", notes),
        ])
    }

    #[test]
    fn slides_come_in_the_presentations_order_with_their_titles_levels_and_notes() {
        let r = rendered(&pptx());
        assert_eq!(r.parts, Some(3));
        assert_eq!(r.shown, Some((1, 3)));
        assert_eq!(
            r.text,
            "## Slide 1: Opening\n- Why it matters\nNotes: Say this slowly.\n\n## Slide 2: Methods\n- Sampled 40 sites\n  - by hand\n\n## Slide 3: Backup (hidden)\n- Spare\n"
        );
        assert_eq!(r.notes, ["1 of the slides shown hidden in the presentation"]);
    }

    /// A slide's pictures are named where they stand, with their
    /// description when the file gives one: a slide of pictures does not
    /// read as an empty slide.
    #[test]
    fn a_slides_pictures_are_named_with_their_descriptions() {
        let presentation = br#"<p:presentation xmlns:p="p" xmlns:r="r"><p:sldIdLst><p:sldId id="256" r:id="rId2"/></p:sldIdLst></p:presentation>"#;
        let rels = br#"<Relationships><Relationship Id="rId2" Target="slides/slide1.xml"/></Relationships>"#;
        let pic = |descr: &str| {
            format!(r#"<p:pic><p:nvPicPr><p:cNvPr id="4" name="Picture 3"{descr}/><p:cNvPicPr/><p:nvPr/></p:nvPicPr><p:blipFill><a:blip r:embed="rId9"/></p:blipFill></p:pic>"#)
        };
        let s1 = format!(
            r#"<p:sld xmlns:p="p" xmlns:a="a" xmlns:r="r"><p:cSld><p:spTree><p:sp><p:nvSpPr><p:cNvPr id="2" name="Title 1"/><p:nvPr><p:ph type="title"/></p:nvPr></p:nvSpPr><p:txBody><a:p><a:r><a:t>Photos</a:t></a:r></a:p></p:txBody></p:sp>{}{}</p:spTree></p:cSld></p:sld>"#,
            pic(r#" descr="A map of the  sites""#),
            pic("")
        );
        let r = rendered(&zip_of(&[
            ("[Content_Types].xml", TYPES),
            ("ppt/presentation.xml", presentation),
            ("ppt/_rels/presentation.xml.rels", rels),
            ("ppt/slides/slide1.xml", s1.as_bytes()),
        ]));
        assert_eq!(r.text, "## Slide 1: Photos\n[picture: A map of the sites]\n[picture]\n");
    }

    #[test]
    fn a_range_of_slides_is_read_and_one_past_the_last_is_refused() {
        let answer = read_document(&pptx(), &Request { op: Op::Read, first: Some(2), last: Some(2), stop_after: 1 << 20 });
        let Answer::Read(r) = answer else { panic!("{answer:?}") };
        assert_eq!(r.text, "## Slide 2: Methods\n- Sampled 40 sites\n  - by hand\n");
        assert_eq!(r.shown, Some((2, 2)));
        let answer = read_document(&pptx(), &Request { op: Op::Read, first: Some(4), last: None, stop_after: 1 << 20 });
        assert_eq!(answer, Answer::Refused(Refusal::Range { what: "has 3 slides; first=4 is past the last".into() }));
        let probe = read_document(&pptx(), &Request { op: Op::Probe, first: None, last: None, stop_after: 0 });
        assert!(matches!(probe, Answer::Read(ref r) if r.parts == Some(3) && r.text.is_empty()), "{probe:?}");
    }

    #[test]
    fn a_target_is_resolved_from_the_directory_of_the_part_that_names_it() {
        assert_eq!(resolve("ppt", "slides/slide1.xml"), "ppt/slides/slide1.xml");
        assert_eq!(resolve("ppt/slides", "../notesSlides/notesSlide1.xml"), "ppt/notesSlides/notesSlide1.xml");
        assert_eq!(resolve("ppt", "/ppt/slides/slide9.xml"), "ppt/slides/slide9.xml");
    }
}
