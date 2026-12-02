//! Spreadsheets (.xlsx, .xlsm, .xlsb, .xls, .ods) through calamine: each
//! sheet as `## Sheet n: <name> (A1:F230)` and a Markdown table of the cells
//! it holds, the row number first in each row and the column letters in the
//! header. Values only, as last computed (no formula is evaluated); dates
//! in ISO form. A sheet is read a cell at a time where calamine can (xlsx,
//! xlsb), so a sparse sheet takes no memory for its empty cells; calamine
//! reads an xls or an ods sheet whole. At most [`CELLS_MAX`] cells are read
//! of one request, [`CELL_CHARS_MAX`] characters of each and the first
//! [`COLUMNS_SHOWN`] columns of a sheet; what is left out is said.

use std::collections::BTreeMap;
use std::io::Cursor;

use calamine::{Data, DataRef, ExcelDateTime, Reader, SheetType, SheetVisible};

use super::office::{damaged, range_of, Op, Out, Rendered, Refusal, Request};
use super::Format;

/// Cells read of one request.
pub const CELLS_MAX: usize = 1_000_000;
/// Columns of a sheet shown, from its first.
pub const COLUMNS_SHOWN: u32 = 200;
/// Characters of one cell shown.
pub const CELL_CHARS_MAX: usize = 2_000;

/// A column's letters: 0 is A, 26 is AA.
pub fn column_name(col: u32) -> String {
    let mut n = u64::from(col) + 1;
    let mut letters = Vec::new();
    while n > 0 {
        let r = ((n - 1) % 26) as u8;
        letters.push(b'A' + r);
        n = (n - 1) / 26;
    }
    letters.reverse();
    String::from_utf8(letters).expect("ASCII letters")
}

fn datetime_text(e: &ExcelDateTime) -> String {
    if e.is_duration()
        && let Some(d) = e.as_duration()
    {
        let secs = d.num_seconds();
        return format!("{}:{:02}:{:02}", secs / 3600, (secs / 60) % 60, secs % 60);
    }
    match e.as_datetime() {
        // A time of day is a serial below 1, the fraction of a day: its
        // datetime falls on the epoch's day (1899-12-31), which no cell
        // means, so it is said as the time alone, midnight included.
        Some(t) if (0.0..1.0).contains(&e.as_f64()) => t.format("%H:%M:%S").to_string(),
        Some(t) if t.time() == chrono::NaiveTime::MIN => t.format("%Y-%m-%d").to_string(),
        Some(t) => t.format("%Y-%m-%dT%H:%M:%S").to_string(),
        None => e.as_f64().to_string(),
    }
}

fn cut(text: String) -> String {
    match text.char_indices().nth(CELL_CHARS_MAX) {
        Some((i, _)) => format!("{}…", &text[..i]),
        None => text,
    }
}

fn data_text(d: &Data) -> Option<String> {
    Some(cut(match d {
        Data::Empty => return None,
        Data::String(s) if s.is_empty() => return None,
        Data::String(s) => s.clone(),
        Data::Int(i) => i.to_string(),
        Data::Float(f) => f.to_string(),
        Data::Bool(b) => if *b { "TRUE".into() } else { "FALSE".into() },
        Data::DateTime(e) => datetime_text(e),
        Data::DateTimeIso(s) | Data::DurationIso(s) => s.clone(),
        Data::Error(e) => e.to_string(),
    }))
}

fn data_ref_text(d: &DataRef<'_>) -> Option<String> {
    Some(cut(match d {
        DataRef::Empty => return None,
        DataRef::String(s) if s.is_empty() => return None,
        DataRef::SharedString("") => return None,
        DataRef::String(s) => s.clone(),
        DataRef::SharedString(s) => s.to_string(),
        DataRef::Int(i) => i.to_string(),
        DataRef::Float(f) => f.to_string(),
        DataRef::Bool(b) => if *b { "TRUE".into() } else { "FALSE".into() },
        DataRef::DateTime(e) => datetime_text(e),
        DataRef::DateTimeIso(s) | DataRef::DurationIso(s) => s.clone(),
        DataRef::Error(e) => e.to_string(),
    }))
}

/// The cells one sheet holds, by row and column, collected to bounds: the
/// cells read of the request, and no more text than the answer can take.
struct Grid {
    rows: BTreeMap<u32, BTreeMap<u32, String>>,
    bytes: usize,
    room: usize,
    /// Cells read of the whole request.
    read: usize,
    /// The bound of cells was met.
    stopped_at_cells: bool,
    /// The text went past what the answer can take.
    full: bool,
}

impl Grid {
    /// False once a bound is met: the sheet is read no further.
    fn put(&mut self, row: u32, col: u32, text: Option<String>) -> bool {
        self.read += 1;
        if self.read > CELLS_MAX {
            self.stopped_at_cells = true;
            return false;
        }
        let Some(text) = text else { return true };
        self.bytes += text.len() + 4;
        self.rows.entry(row).or_default().insert(col, text);
        if self.bytes > self.room {
            self.full = true;
            return false;
        }
        true
    }
}

/// The workbook, in calamine's reader for its format.
enum Book<'a> {
    Xlsx(calamine::Xlsx<Cursor<&'a [u8]>>),
    Xlsb(calamine::Xlsb<Cursor<&'a [u8]>>),
    Xls(calamine::Xls<Cursor<&'a [u8]>>),
    Ods(calamine::Ods<Cursor<&'a [u8]>>),
}

impl Book<'_> {
    fn sheets(&self) -> Vec<calamine::Sheet> {
        match self {
            Book::Xlsx(b) => b.sheets_metadata().to_vec(),
            Book::Xlsb(b) => b.sheets_metadata().to_vec(),
            Book::Xls(b) => b.sheets_metadata().to_vec(),
            Book::Ods(b) => b.sheets_metadata().to_vec(),
        }
    }

    /// The sheet's cells into the grid, in their order.
    fn fill(&mut self, name: &str, grid: &mut Grid, format: Format) -> Result<(), Refusal> {
        let fault = |e: &dyn std::fmt::Display| damaged(format, format!("its sheet {name} cannot be read ({e})"));
        match self {
            Book::Xlsx(b) => {
                let mut cells = b.worksheet_cells_reader(name).map_err(|e| fault(&e))?;
                while let Some(cell) = cells.next_cell().map_err(|e| fault(&e))? {
                    let (row, col) = cell.get_position();
                    if !grid.put(row, col, data_ref_text(cell.get_value())) {
                        break;
                    }
                }
            }
            Book::Xlsb(b) => {
                let mut cells = b.worksheet_cells_reader(name).map_err(|e| fault(&e))?;
                while let Some(cell) = cells.next_cell().map_err(|e| fault(&e))? {
                    let (row, col) = cell.get_position();
                    if !grid.put(row, col, data_ref_text(cell.get_value())) {
                        break;
                    }
                }
            }
            Book::Xls(b) => {
                let range = b.worksheet_range(name).map_err(|e| fault(&e))?;
                let (r0, c0) = range.start().unwrap_or((0, 0));
                for (r, c, v) in range.used_cells() {
                    if !grid.put(r0 + r as u32, c0 + c as u32, data_text(v)) {
                        break;
                    }
                }
            }
            Book::Ods(b) => {
                let range = b.worksheet_range(name).map_err(|e| fault(&e))?;
                let (r0, c0) = range.start().unwrap_or((0, 0));
                for (r, c, v) in range.used_cells() {
                    if !grid.put(r0 + r as u32, c0 + c as u32, data_text(v)) {
                        break;
                    }
                }
            }
        }
        Ok(())
    }
}

fn open(bytes: &[u8], format: Format) -> Result<Book<'_>, Refusal> {
    let cursor = Cursor::new(bytes);
    let fault = |e: &dyn std::fmt::Display| damaged(format, format!("its workbook cannot be opened ({e})"));
    Ok(match format {
        Format::Xlsx => Book::Xlsx(calamine::Xlsx::new(cursor).map_err(|e| fault(&e))?),
        Format::Xlsb => Book::Xlsb(calamine::Xlsb::new(cursor).map_err(|e| fault(&e))?),
        Format::Xls => Book::Xls(calamine::Xls::new(cursor).map_err(|e| match e {
            calamine::XlsError::Password => Refusal::Protected,
            e => fault(&e),
        })?),
        Format::Ods => Book::Ods(calamine::Ods::new(cursor).map_err(|e| match e {
            calamine::OdsError::Password => Refusal::Protected,
            e => fault(&e),
        })?),
        other => return Err(damaged(other, "it is not a spreadsheet")),
    })
}

pub fn read(bytes: &[u8], format: Format, request: &Request) -> Result<Rendered, Refusal> {
    let mut book = open(bytes, format)?;
    let sheets = book.sheets();
    let count = u32::try_from(sheets.len()).unwrap_or(u32::MAX);
    let mut rendered = Rendered { format, title: None, parts: Some(count), shown: None, text: String::new(), cut: false, notes: Vec::new() };
    if request.op == Op::Probe {
        return Ok(rendered);
    }
    let (first, last) = range_of(request, count, "sheets")?;
    rendered.shown = Some((first, last));
    let mut out = Out::new(request.stop_after);
    let mut grid = Grid { rows: BTreeMap::new(), bytes: 0, room: request.stop_after, read: 0, stopped_at_cells: false, full: false };
    let mut hidden = 0;
    for n in first..=last {
        let sheet = &sheets[(n - 1) as usize];
        grid.rows.clear();
        grid.bytes = 0;
        let is_hidden = matches!(sheet.visible, SheetVisible::Hidden | SheetVisible::VeryHidden);
        if is_hidden {
            hidden += 1;
        }
        let mut heading = format!("## Sheet {n}: {}", sheet.name);
        if sheet.typ == SheetType::ChartSheet {
            heading.push_str(" (a chart sheet: it holds no cells)");
            if !out.block(&heading) {
                break;
            }
            continue;
        }
        if !matches!(sheet.typ, SheetType::WorkSheet) {
            heading.push_str(" (no worksheet: not read)");
            if !out.block(&heading) {
                break;
            }
            continue;
        }
        book.fill(&sheet.name, &mut grid, format)?;
        let cols = grid.rows.values().flat_map(|r| r.keys().copied());
        let (min_col, max_col) = cols.fold((u32::MAX, 0u32), |(lo, hi), c| (lo.min(c), hi.max(c)));
        if grid.rows.is_empty() {
            heading.push_str(" (empty)");
        } else {
            let first_row = *grid.rows.keys().next().expect("a row");
            let last_row = *grid.rows.keys().next_back().expect("a row");
            // A sheet read in part (the answer's room, or the bound of cells,
            // was met) names the cells read and says so: the range is not
            // the sheet's.
            let part = if grid.full || grid.stopped_at_cells { " read so far" } else { "" };
            heading.push_str(&format!(" ({}{}:{}{}{part})", column_name(min_col), first_row + 1, column_name(max_col), last_row + 1));
        }
        if is_hidden {
            heading.push_str(" (hidden)");
        }
        if !out.block(&heading) {
            break;
        }
        if grid.rows.is_empty() {
            continue;
        }
        let last_col = max_col.min(min_col.saturating_add(COLUMNS_SHOWN - 1));
        let mut header = String::from("| |");
        for c in min_col..=last_col {
            header.push_str(&format!(" {} |", column_name(c)));
        }
        let rule = format!("|---|{}", " --- |".repeat((last_col - min_col + 1) as usize));
        if !out.line(&header) || !out.line(&rule) {
            break;
        }
        let escape = |s: &str| s.replace('|', "\\|").replace("\r\n", "<br>").replace('\n', "<br>");
        let mut full = false;
        for (row, cells) in &grid.rows {
            let mut line = format!("| {} |", row + 1);
            for c in min_col..=last_col {
                line.push(' ');
                if let Some(v) = cells.get(&c) {
                    line.push_str(&escape(v));
                }
                line.push_str(" |");
            }
            if !out.line(&line) {
                full = true;
                break;
            }
        }
        if max_col > last_col {
            rendered.notes.push(format!("sheet {n}: the columns after {} are not shown (the first {COLUMNS_SHOWN} of a sheet are)", column_name(last_col)));
        }
        if full || grid.full {
            out.cut = true;
            break;
        }
        if grid.stopped_at_cells {
            rendered.notes.push(format!("read to its first {CELLS_MAX} cells (a bound against hostile files): the rest of sheet {n} and the sheets after it are not shown"));
            break;
        }
    }
    if hidden > 0 {
        rendered.notes.push(format!("{hidden} of the sheets shown hidden in the workbook"));
    }
    rendered.text = out.text;
    rendered.cut = out.cut;
    Ok(rendered)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::super::office::tests::{rendered, zip_of};
    use super::super::office::{read_document, Answer, Op, Request};
    use super::*;

    /// A time of day (a serial below 1) is said as the time alone, midnight
    /// included, in the 1900 system and the 1904 one; a date keeps its day,
    /// a date with a time both, and a duration stays a duration.
    #[test]
    fn a_time_of_day_is_said_as_a_time_and_a_date_keeps_its_day() {
        use calamine::ExcelDateTimeType::{DateTime, TimeDelta};
        let at = |v: f64, is_1904: bool| datetime_text(&ExcelDateTime::new(v, DateTime, is_1904));
        assert_eq!(at(0.25, false), "06:00:00");
        assert_eq!(at(0.0, false), "00:00:00", "midnight keeps its time");
        assert_eq!(at(23.5 / 24.0, false), "23:30:00");
        assert_eq!(at(0.5, true), "12:00:00");
        assert_eq!(at(45658.0, false), "2025-01-01");
        assert_eq!(at(46022.5, false), "2025-12-31T12:00:00");
        assert_eq!(datetime_text(&ExcelDateTime::new(1.5, TimeDelta, false)), "36:00:00");
    }

    const TYPES: &[u8] = br#"<Types><Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/></Types>"#;

    /// An OpenDocument spreadsheet and its template are read by calamine:
    /// the template's media type extends the spreadsheet's, and calamine
    /// compares the spreadsheet's 46 bytes.
    #[test]
    fn an_opendocument_spreadsheet_and_its_template_read_as_sheets() {
        let content = br#"<?xml version="1.0" encoding="UTF-8"?><office:document-content xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0" xmlns:table="urn:oasis:names:tc:opendocument:xmlns:table:1.0" xmlns:text="urn:oasis:names:tc:opendocument:xmlns:text:1.0" office:version="1.3"><office:body><office:spreadsheet><table:table table:name="Counts"><table:table-row><table:table-cell office:value-type="string"><text:p>Site</text:p></table:table-cell><table:table-cell office:value-type="float" office:value="3"><text:p>3</text:p></table:table-cell></table:table-row></table:table></office:spreadsheet></office:body></office:document-content>"#;
        for mimetype in ["application/vnd.oasis.opendocument.spreadsheet", "application/vnd.oasis.opendocument.spreadsheet-template"] {
            let manifest = format!(r#"<manifest:manifest xmlns:manifest="urn:oasis:names:tc:opendocument:xmlns:manifest:1.0" manifest:version="1.3"><manifest:file-entry manifest:full-path="/" manifest:media-type="{mimetype}"/><manifest:file-entry manifest:full-path="content.xml" manifest:media-type="text/xml"/></manifest:manifest>"#);
            let r = rendered(&zip_of(&[("mimetype", mimetype.as_bytes()), ("content.xml", content), ("META-INF/manifest.xml", manifest.as_bytes())]));
            assert_eq!((r.format, r.parts), (Format::Ods, Some(1)), "{mimetype}");
            assert!(r.text.contains("## Sheet 1: Counts") && r.text.contains("Site") && r.text.contains('3'), "{mimetype}: {}", r.text);
            assert_eq!(r.title, None, "no meta.xml, no title");
        }
        // Its title, from meta.xml, as an OpenDocument text's.
        let meta = br#"<office:document-meta xmlns:office="o" xmlns:dc="dc"><office:meta><dc:title>Site counts</dc:title></office:meta></office:document-meta>"#;
        let mimetype = "application/vnd.oasis.opendocument.spreadsheet";
        let manifest = format!(r#"<manifest:manifest xmlns:manifest="urn:oasis:names:tc:opendocument:xmlns:manifest:1.0" manifest:version="1.3"><manifest:file-entry manifest:full-path="/" manifest:media-type="{mimetype}"/><manifest:file-entry manifest:full-path="content.xml" manifest:media-type="text/xml"/></manifest:manifest>"#);
        let r = rendered(&zip_of(&[("mimetype", mimetype.as_bytes()), ("content.xml", content), ("meta.xml", meta), ("META-INF/manifest.xml", manifest.as_bytes())]));
        assert_eq!(r.title.as_deref(), Some("Site counts"));
    }

    /// A workbook's title is its core properties' (`docProps/core.xml`).
    #[test]
    fn a_workbooks_title_is_read_from_its_core_properties() {
        let core = br#"<cp:coreProperties xmlns:cp="cp" xmlns:dc="dc"><dc:title>Quarterly results</dc:title></cp:coreProperties>"#;
        let bytes = xlsx();
        let mut parts: Vec<(String, Vec<u8>)> = {
            let mut archive = zip::ZipArchive::new(std::io::Cursor::new(&bytes)).unwrap();
            (0..archive.len())
                .map(|i| {
                    let mut f = archive.by_index(i).unwrap();
                    let mut b = Vec::new();
                    std::io::Read::read_to_end(&mut f, &mut b).unwrap();
                    (f.name().expect("a part's name").to_string(), b)
                })
                .collect()
        };
        parts.push(("docProps/core.xml".to_string(), core.to_vec()));
        let refs: Vec<(&str, &[u8])> = parts.iter().map(|(n, b)| (n.as_str(), b.as_slice())).collect();
        assert_eq!(rendered(&zip_of(&refs)).title.as_deref(), Some("Quarterly results"));
        assert_eq!(rendered(&xlsx()).title, None);
    }

    /// A workbook of two sheets, the second hidden; dates by the built-in
    /// format 14; a sparse cell far out.
    pub(crate) fn xlsx() -> Vec<u8> {
        let workbook = br#"<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><sheets><sheet name="Results" sheetId="1" r:id="rId1"/><sheet name="Raw" sheetId="2" state="hidden" r:id="rId2"/></sheets></workbook>"#;
        let rels = br#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/><Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet2.xml"/><Relationship Id="rId3" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/sharedStrings" Target="sharedStrings.xml"/><Relationship Id="rId4" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/styles" Target="styles.xml"/></Relationships>"#;
        let strings = br#"<sst xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><si><t>Site</t></si><si><t>Date</t></si><si><t>a|b</t></si></sst>"#;
        let styles = br#"<styleSheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><cellXfs count="2"><xf numFmtId="0"/><xf numFmtId="14" applyNumberFormat="1"/></cellXfs></styleSheet>"#;
        let sheet1 = br#"<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetData><row r="1"><c r="A1" t="s"><v>0</v></c><c r="B1" t="s"><v>1</v></c><c r="C1"><v>2.5</v></c></row><row r="2"><c r="A2" t="s"><v>2</v></c><c r="B2" s="1"><v>45992</v></c><c r="C2" t="b"><v>1</v></c></row><row r="9"><c r="D9"><v>7</v></c></row></sheetData></worksheet>"#;
        let sheet2 = br#"<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetData><row r="1"><c r="A1" t="inlineStr"><is><t>raw</t></is></c></row></sheetData></worksheet>"#;
        let package = br#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/></Relationships>"#;
        zip_of(&[
            ("[Content_Types].xml", TYPES),
            ("_rels/.rels", package),
            ("xl/workbook.xml", workbook),
            ("xl/_rels/workbook.xml.rels", rels),
            ("xl/sharedStrings.xml", strings),
            ("xl/styles.xml", styles),
            ("xl/worksheets/sheet1.xml", sheet1),
            ("xl/worksheets/sheet2.xml", sheet2),
        ])
    }

    #[test]
    fn a_workbook_reads_each_sheet_as_a_table_of_the_cells_it_holds() {
        let r = rendered(&xlsx());
        assert_eq!(r.format, Format::Xlsx);
        assert_eq!(r.parts, Some(2));
        assert_eq!(
            r.text,
            "## Sheet 1: Results (A1:D9)\n| | A | B | C | D |\n|---| --- | --- | --- | --- |\n| 1 | Site | Date | 2.5 |  |\n| 2 | a\\|b | 2025-12-01 | TRUE |  |\n| 9 |  |  |  | 7 |\n\n## Sheet 2: Raw (A1:A1) (hidden)\n| | A |\n|---| --- |\n| 1 | raw |\n"
        );
        assert_eq!(r.notes, ["1 of the sheets shown hidden in the workbook"]);
    }

    #[test]
    fn a_range_of_sheets_is_read_and_a_probe_counts_them() {
        let answer = read_document(&xlsx(), &Request { op: Op::Read, first: Some(2), last: Some(2), stop_after: 1 << 20 });
        let Answer::Read(r) = answer else { panic!("{answer:?}") };
        assert!(r.text.starts_with("## Sheet 2: Raw"), "{}", r.text);
        let probe = read_document(&xlsx(), &Request { op: Op::Probe, first: None, last: None, stop_after: 0 });
        assert!(matches!(probe, Answer::Read(ref r) if r.parts == Some(2) && r.text.is_empty()), "{probe:?}");
    }

    /// An Excel 97–2003 workbook built record by record (BIFF8 in the
    /// `Workbook` stream of a compound file): one sheet, "Data", with a
    /// number in A1 and a label in B2.
    fn xls() -> Vec<u8> {
        use std::io::Write;
        fn record(kind: u16, data: &[u8]) -> Vec<u8> {
            let mut r = kind.to_le_bytes().to_vec();
            r.extend_from_slice(&u16::try_from(data.len()).unwrap().to_le_bytes());
            r.extend_from_slice(data);
            r
        }
        let bof = |kind: u16| {
            let mut d = 0x0600u16.to_le_bytes().to_vec();
            d.extend_from_slice(&kind.to_le_bytes());
            d.extend_from_slice(&[0; 12]);
            record(0x0809, &d)
        };
        let name = b"Data";
        let boundsheet_len = 4 + 4 + 2 + 2 + name.len();
        let globals_len = bof(0x0005).len() + boundsheet_len + 4;
        let mut sheet_entry = u32::try_from(globals_len).unwrap().to_le_bytes().to_vec();
        sheet_entry.extend_from_slice(&[0, 0, u8::try_from(name.len()).unwrap(), 0]);
        sheet_entry.extend_from_slice(name);
        let mut stream = bof(0x0005);
        stream.extend(record(0x0085, &sheet_entry));
        stream.extend(record(0x000A, &[]));
        assert_eq!(stream.len(), globals_len);
        stream.extend(bof(0x0010));
        let mut dims = Vec::new();
        for v in [0u32, 2] {
            dims.extend_from_slice(&v.to_le_bytes());
        }
        for v in [0u16, 2, 0] {
            dims.extend_from_slice(&v.to_le_bytes());
        }
        stream.extend(record(0x0200, &dims));
        let mut number = Vec::new();
        for v in [0u16, 0, 0] {
            number.extend_from_slice(&v.to_le_bytes());
        }
        number.extend_from_slice(&42.5f64.to_le_bytes());
        stream.extend(record(0x0203, &number));
        let text = b"tagged";
        let mut label = Vec::new();
        for v in [1u16, 1, 0, u16::try_from(text.len()).unwrap()] {
            label.extend_from_slice(&v.to_le_bytes());
        }
        label.push(0);
        label.extend_from_slice(text);
        stream.extend(record(0x0204, &label));
        stream.extend(record(0x000A, &[]));
        let mut file = cfb::CompoundFile::create(Cursor::new(Vec::new())).unwrap();
        file.create_stream("/Workbook").unwrap().write_all(&stream).unwrap();
        file.into_inner().into_inner()
    }

    #[test]
    fn an_excel_97_2003_workbook_is_read_through_its_compound_file() {
        let r = rendered(&xls());
        assert_eq!(r.format, Format::Xls);
        assert_eq!(r.parts, Some(1));
        assert_eq!(r.text, "## Sheet 1: Data (A1:B2)\n| | A | B |\n|---| --- | --- |\n| 1 | 42.5 |  |\n| 2 |  | tagged |\n");
    }

    #[test]
    fn a_column_is_named_by_its_letters() {
        assert_eq!(column_name(0), "A");
        assert_eq!(column_name(25), "Z");
        assert_eq!(column_name(26), "AA");
        assert_eq!(column_name(16383), "XFD");
    }

    #[test]
    fn a_sheet_past_the_answers_room_is_cut() {
        let answer = read_document(&xlsx(), &Request { op: Op::Read, first: Some(1), last: None, stop_after: 80 });
        let Answer::Read(r) = answer else { panic!("{answer:?}") };
        assert!(r.cut);
        assert!(r.text.len() <= 80);
    }

    /// A sheet read in part names the cells read and says so: its heading
    /// is not taken for the sheet's extent (the whole sheet is A1:D9).
    #[test]
    fn a_sheet_read_in_part_says_its_range_is_what_was_read() {
        let answer = read_document(&xlsx(), &Request { op: Op::Read, first: Some(1), last: None, stop_after: 50 });
        let Answer::Read(r) = answer else { panic!("{answer:?}") };
        assert!(r.cut && r.text.starts_with("## Sheet 1: Results (A1:C2 read so far)"), "{}", r.text);
        let answer = read_document(&xlsx(), &Request { op: Op::Read, first: Some(1), last: Some(1), stop_after: 1 << 20 });
        let Answer::Read(r) = answer else { panic!("{answer:?}") };
        assert!(r.text.starts_with("## Sheet 1: Results (A1:D9)\n"), "{}", r.text);
    }
}
