//! Poppler, the PDF reader: `pdfinfo` for what a document is, `pdftotext`
//! for the text of a range of pages, `pdftoppm` for one page as a picture.
//!
//! Each runs confined (`tools::confined`) with the document on its stdin as
//! `-`, which Poppler 25.10.0 reads as `fd://0` in all three
//! (`utils/pdfinfo.cc`, `pdftotext.cc`, `pdftoppm.cc`); no program is ever
//! given a path. `pdftotext` built by CMake does not enforce a document's
//! copy permission (`ENFORCE_PERMISSIONS` is never defined), so a PDF that
//! only an owner password restricts is read. Poppler's own words for a
//! failure become a [`DocumentRefusal`]: "Incorrect password"
//! (`poppler/SecurityHandler.cc`) is a protected document, its first other
//! line the reason a damaged one gives.

use std::path::{Path, PathBuf};
use std::time::Duration;

use super::{refusal_of_run, run, stopped_how, DocumentRefusal, Input, Ran, READER_LIMITS, READER_WALL};
use crate::tools::ChildLimits;

/// What `pdfinfo` may answer: its lines, the title among them.
const INFO_MAX: usize = 64 * 1024;
/// The resolution a page is drawn at, unless that makes more pixels than
/// [`PICTURE_PIXELS_MAX`]. My estimate: an A4 page is 2.9 megapixels at it,
/// and its body text stays readable.
pub const PICTURE_DPI: u32 = 150;
/// The most pixels a page is drawn with; a larger page (a poster, a plan)
/// is drawn at the resolution that gives this many. My estimate, under the
/// media store's decode cap (`MEDIA_DECODE_PIXELS_MAX`).
pub const PICTURE_PIXELS_MAX: f64 = 24_000_000.0;
/// The lowest resolution a page is drawn at, however large it is.
const PICTURE_DPI_MIN: u32 = 18;

/// The three programs and the bounds they run under.
pub struct Poppler {
    pdfinfo: PathBuf,
    pdftotext: PathBuf,
    pdftoppm: PathBuf,
    limits: ChildLimits,
    wall: Duration,
}

/// What `pdfinfo` says of a document.
#[derive(Debug, Clone, PartialEq)]
pub struct PdfInfo {
    pub pages: u32,
    pub title: Option<String>,
    /// The flags of a document an owner password restricts, as `pdfinfo`
    /// writes them (`print:yes copy:no change:no addNotes:no
    /// algorithm:AES`); none when it is not encrypted.
    pub encrypted: Option<String>,
    /// The size in points of the page asked about, or of the first.
    pub page_size: Option<(f64, f64)>,
}

/// A page drawn as a picture.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Picture {
    Png(Vec<u8>),
    Jpeg(Vec<u8>),
}

impl Poppler {
    /// The image's programs (`embra_boot::documents`).
    pub fn system() -> Self {
        Self::with_programs(
            embra_boot::documents::PDFINFO,
            embra_boot::documents::PDFTOTEXT,
            embra_boot::documents::PDFTOPPM,
        )
    }

    pub fn with_programs(pdfinfo: impl Into<PathBuf>, pdftotext: impl Into<PathBuf>, pdftoppm: impl Into<PathBuf>) -> Self {
        Self {
            pdfinfo: pdfinfo.into(),
            pdftotext: pdftotext.into(),
            pdftoppm: pdftoppm.into(),
            limits: READER_LIMITS,
            wall: READER_WALL,
        }
    }

    /// The same programs under other bounds (a test's stand-ins record
    /// what they were given in files, which a reader may not write).
    #[cfg(test)]
    pub(crate) fn with_limits(mut self, limits: ChildLimits) -> Self {
        self.limits = limits;
        self
    }

    /// A run of `program` with `args`, as an answer or as the refusal its
    /// failure says. A run cut at `max` bytes is an answer.
    async fn call(&self, program: &Path, args: &[String], input: Input<'_>, max: usize, name: &str) -> Result<Ran, DocumentRefusal> {
        let mut cmd = crate::tools::confined(program, self.limits);
        cmd.args(args);
        let ran = run(cmd, input, max, self.wall)
            .await
            .map_err(|e| refusal_of_run(name, program, e))?;
        if ran.status.success() || ran.stdout_cut {
            Ok(ran)
        } else {
            Err(failure(name, program, &ran))
        }
    }

    /// What the document is: its page count, title, protection, and the
    /// size of `page` (or of the first page).
    pub async fn info(&self, name: &str, input: Input<'_>, page: Option<u32>) -> Result<PdfInfo, DocumentRefusal> {
        let mut args = vec!["-enc".to_string(), "UTF-8".to_string()];
        if let Some(p) = page {
            args.extend(["-f".to_string(), p.to_string(), "-l".to_string(), p.to_string()]);
        }
        args.push("-".to_string());
        let ran = self.call(&self.pdfinfo, &args, input, INFO_MAX, name).await?;
        parse_info(&String::from_utf8_lossy(&ran.stdout)).ok_or_else(|| DocumentRefusal::Damaged {
            name: name.to_string(),
            format: "PDF".to_string(),
            reason: "pdfinfo named no page count".to_string(),
        })
    }

    /// The text of pages `first` to `last`, one string a page, read to
    /// `max` bytes of it in all; `true` when the text went on past them.
    pub async fn text(&self, name: &str, input: Input<'_>, first: u32, last: u32, max: usize) -> Result<(Vec<String>, bool), DocumentRefusal> {
        let args: Vec<String> = ["-f", &first.to_string(), "-l", &last.to_string(), "-enc", "UTF-8", "-eol", "unix", "-", "-"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let ran = self.call(&self.pdftotext, &args, input, max, name).await?;
        Ok((split_pages(&String::from_utf8_lossy(&ran.stdout)), ran.stdout_cut))
    }

    /// Page `page` drawn at `dpi`, as a PNG, or as a JPEG at quality 90 when
    /// `jpeg`; none when the picture is larger than `max` bytes.
    pub async fn picture(&self, name: &str, input: Input<'_>, page: u32, dpi: u32, jpeg: bool, max: usize) -> Result<Option<Picture>, DocumentRefusal> {
        let mut args: Vec<String> = ["-f", &page.to_string(), "-l", &page.to_string(), "-r", &dpi.to_string()]
            .iter()
            .map(|s| s.to_string())
            .collect();
        if jpeg {
            args.extend(["-jpeg".to_string(), "-jpegopt".to_string(), "quality=90".to_string()]);
        } else {
            args.push("-png".to_string());
        }
        args.push("-".to_string());
        let ran = self.call(&self.pdftoppm, &args, input, max, name).await?;
        if ran.stdout_cut {
            return Ok(None);
        }
        Ok(Some(if jpeg { Picture::Jpeg(ran.stdout) } else { Picture::Png(ran.stdout) }))
    }
}

/// A run that ended with a failure, as the refusal Poppler's words say.
fn failure(name: &str, program: &Path, ran: &Ran) -> DocumentRefusal {
    if ran.stderr.contains("Incorrect password") {
        return DocumentRefusal::Protected { name: name.to_string() };
    }
    if let Some(how) = stopped_how(&ran.status, &ran.stderr) {
        return DocumentRefusal::Stopped { name: name.to_string(), how };
    }
    let reason = ran
        .stderr
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .map(|l| crate::tools::sessions::truncate_str(l, 300).to_string())
        .unwrap_or_else(|| {
            let program = program.file_name().and_then(|n| n.to_str()).unwrap_or("poppler");
            match ran.status.code() {
                Some(code) => format!("{program} ended with status {code} and said nothing"),
                None => format!("{program} ended and said nothing"),
            }
        });
    DocumentRefusal::Damaged { name: name.to_string(), format: "PDF".to_string(), reason }
}

/// `pdfinfo`'s answer read: the page count, the title, the protection's
/// flags and the first page size it names. None without a page count.
pub fn parse_info(text: &str) -> Option<PdfInfo> {
    let (mut pages, mut title, mut encrypted, mut page_size) = (None, None, None, None);
    for line in text.lines() {
        if let Some(v) = line.strip_prefix("Pages:") {
            pages = v.trim().parse::<u32>().ok();
        } else if let Some(v) = line.strip_prefix("Title:") {
            let v = v.trim();
            if !v.is_empty() {
                title = Some(v.to_string());
            }
        } else if let Some(v) = line.strip_prefix("Encrypted:") {
            if let Some(flags) = v.trim().strip_prefix("yes") {
                encrypted = Some(flags.trim().trim_start_matches('(').trim_end_matches(')').trim().to_string());
            }
        } else if line.starts_with("Page ")
            && page_size.is_none()
            && let Some((_, v)) = line.split_once("size:")
        {
            page_size = parse_size(v);
        }
    }
    Some(PdfInfo { pages: pages?, title, encrypted, page_size })
}

/// `612 x 792 pts (letter)` → (612, 792).
fn parse_size(v: &str) -> Option<(f64, f64)> {
    let mut words = v.split_whitespace();
    let w = words.next()?.parse::<f64>().ok()?;
    (words.next()? == "x").then_some(())?;
    let h = words.next()?.parse::<f64>().ok()?;
    Some((w, h))
}

/// `pdftotext`'s answer, a page at a time: it ends every page with a form
/// feed.
pub fn split_pages(text: &str) -> Vec<String> {
    let mut pages: Vec<String> = text.split('\u{c}').map(str::to_string).collect();
    if pages.last().is_some_and(|p| p.is_empty()) {
        pages.pop();
    }
    pages
}

/// The resolution a page of `size` points is drawn at: [`PICTURE_DPI`],
/// or the one that gives [`PICTURE_PIXELS_MAX`] pixels for a larger page.
pub fn picture_dpi(size: Option<(f64, f64)>) -> u32 {
    let Some((w, h)) = size.filter(|(w, h)| *w > 0.0 && *h > 0.0) else {
        return PICTURE_DPI;
    };
    let at = |dpi: f64| (w / 72.0 * dpi) * (h / 72.0 * dpi);
    if at(f64::from(PICTURE_DPI)) <= PICTURE_PIXELS_MAX {
        return PICTURE_DPI;
    }
    ((72.0 * (PICTURE_PIXELS_MAX / (w * h)).sqrt()).floor() as u32).max(PICTURE_DPI_MIN)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// A directory of stand-ins for Poppler's three programs. Each records
    /// its arguments and its stdin, answers with the file `<name>.answer`
    /// on stdout and `<name>.error` on stderr, and exits with the status in
    /// `<name>.code` (0 without one). The environment is cleared for a
    /// confined child, so each script names its own directory.
    pub(crate) struct StandIns {
        pub dir: PathBuf,
    }

    impl StandIns {
        pub(crate) fn new() -> Self {
            let dir = std::env::temp_dir().join(format!("embra-poppler-{}-{}", std::process::id(), uuid::Uuid::new_v4().simple()));
            std::fs::create_dir_all(&dir).unwrap();
            for name in ["pdfinfo", "pdftotext", "pdftoppm"] {
                let d = dir.display();
                let script = format!(
                    "#!/bin/sh\nPATH=/usr/bin:/bin\n: > {d}/{name}.args\nfor a in \"$@\"; do printf '%s\\n' \"$a\" >> {d}/{name}.args; done\ncat > {d}/{name}.stdin\n[ -f {d}/{name}.answer ] && cat {d}/{name}.answer\n[ -f {d}/{name}.error ] && cat {d}/{name}.error >&2\n[ -f {d}/{name}.run ] && . {d}/{name}.run\nexit $(cat {d}/{name}.code 2>/dev/null || echo 0)\n"
                );
                let path = dir.join(name);
                std::fs::write(&path, script).unwrap();
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
                // A script just written can be busy for a moment in a process
                // that forks on other threads (ETXTBSY): run it until it runs.
                for _ in 0..100 {
                    match std::process::Command::new(&path).stdin(std::process::Stdio::null()).output() {
                        Err(e) if e.raw_os_error() == Some(libc::ETXTBSY) => std::thread::sleep(Duration::from_millis(10)),
                        _ => break,
                    }
                }
            }
            // The stand-ins run as the readers' user: `nobody` when the tests
            // run as root, as CI's do. The directory is that user's, so they
            // write their records whatever the umask; the records of the
            // warm-up above, written as the tests' own user, go. Not as
            // root, the user is the tests' own and nothing changes hands.
            std::os::unix::fs::chown(&dir, Some(crate::tools::confined_uid()), None).unwrap();
            for name in ["pdfinfo", "pdftotext", "pdftoppm"] {
                for record in ["args", "stdin"] {
                    let _ = std::fs::remove_file(dir.join(format!("{name}.{record}")));
                }
            }
            Self { dir }
        }

        /// The stand-ins under the readers' bounds, but for the files
        /// they record what they were given in.
        pub(crate) fn poppler(&self) -> Poppler {
            Poppler::with_programs(self.dir.join("pdfinfo"), self.dir.join("pdftotext"), self.dir.join("pdftoppm"))
                .with_limits(ChildLimits { file_size: 64 << 20, ..READER_LIMITS })
        }

        pub(crate) fn answer(&self, name: &str, stdout: &[u8], stderr: &str, code: i32) {
            std::fs::write(self.dir.join(format!("{name}.answer")), stdout).unwrap();
            std::fs::write(self.dir.join(format!("{name}.error")), stderr).unwrap();
            std::fs::write(self.dir.join(format!("{name}.code")), code.to_string()).unwrap();
        }

        /// Shell run by the stand-in after its answer (a signal it sends itself).
        pub(crate) fn then_run(&self, name: &str, shell: &str) {
            std::fs::write(self.dir.join(format!("{name}.run")), shell).unwrap();
        }

        pub(crate) fn args(&self, name: &str) -> Vec<String> {
            std::fs::read_to_string(self.dir.join(format!("{name}.args"))).unwrap().lines().map(str::to_string).collect()
        }

        pub(crate) fn stdin(&self, name: &str) -> Vec<u8> {
            std::fs::read(self.dir.join(format!("{name}.stdin"))).unwrap()
        }
    }

    impl Drop for StandIns {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    const INFO: &str = "Title:           A study of things\nAuthor:          Someone\nPages:           3\nEncrypted:       no\nPage size:       612 x 792 pts (letter)\nPage rot:        0\nFile size:       1234 bytes\n";

    #[test]
    fn pdfinfos_answer_is_read_for_its_pages_title_protection_and_size() {
        let info = parse_info(INFO).unwrap();
        assert_eq!(info, PdfInfo { pages: 3, title: Some("A study of things".into()), encrypted: None, page_size: Some((612.0, 792.0)) });
        let restricted = "Title:           \nPages:           12\nEncrypted:       yes (print:yes copy:no change:no addNotes:no algorithm:AES-256)\nPage    2 size:  595.276 x 841.89 pts (A4)\n";
        let info = parse_info(restricted).unwrap();
        assert_eq!(info.pages, 12);
        assert_eq!(info.title, None);
        assert_eq!(info.encrypted.as_deref(), Some("print:yes copy:no change:no addNotes:no algorithm:AES-256"));
        assert_eq!(info.page_size, Some((595.276, 841.89)));
        // A structure's own title, indented, is not the document's.
        assert_eq!(parse_info("    Title:         Figure 1\nPages:           1\n").unwrap().title, None);
        assert_eq!(parse_info("Title: x\n"), None, "no page count, no answer");
    }

    #[test]
    fn the_programs_run_in_the_os_are_the_images_own() {
        let poppler = Poppler::system();
        assert_eq!(poppler.pdfinfo, Path::new(embra_boot::documents::PDFINFO));
        assert_eq!(poppler.pdftotext, Path::new(embra_boot::documents::PDFTOTEXT));
        assert_eq!(poppler.pdftoppm, Path::new(embra_boot::documents::PDFTOPPM));
        assert_eq!(poppler.limits, READER_LIMITS);
        assert_eq!(poppler.wall, READER_WALL);
    }

    #[test]
    fn pdftotexts_answer_is_a_page_for_each_form_feed() {
        assert_eq!(split_pages("one\n\u{c}two\n\u{c}"), vec!["one\n".to_string(), "two\n".to_string()]);
        assert_eq!(split_pages("\u{c}\u{c}"), vec![String::new(), String::new()], "two pages without text");
        assert_eq!(split_pages("cut short"), vec!["cut short".to_string()]);
        assert_eq!(split_pages(""), Vec::<String>::new());
    }

    #[test]
    fn a_page_is_drawn_at_150_dpi_unless_that_passes_24_megapixels() {
        assert_eq!(picture_dpi(Some((612.0, 792.0))), 150);
        assert_eq!(picture_dpi(Some((595.276, 841.89))), 150);
        assert_eq!(picture_dpi(None), 150);
        // A0, a poster of 36 by 48 inches, a plan of 100 metres: each drawn
        // with no more than the bound, the last at the floor.
        for size in [(2384.0, 3370.0), (2592.0, 3456.0)] {
            let dpi = picture_dpi(Some(size));
            assert!(dpi < 150, "{size:?}");
            let pixels = (size.0 / 72.0 * f64::from(dpi)) * (size.1 / 72.0 * f64::from(dpi));
            assert!(pixels <= PICTURE_PIXELS_MAX, "{size:?}: {pixels}");
            let one_more = (size.0 / 72.0 * f64::from(dpi + 1)) * (size.1 / 72.0 * f64::from(dpi + 1));
            assert!(one_more > PICTURE_PIXELS_MAX, "{size:?}: the highest resolution under the bound");
        }
        assert_eq!(picture_dpi(Some((283_000.0, 283_000.0))), PICTURE_DPI_MIN);
    }

    #[tokio::test]
    async fn poppler_is_given_the_document_on_stdin_and_never_a_path() {
        let stand_ins = StandIns::new();
        let poppler = stand_ins.poppler();
        let doc = stand_ins.dir.join("report-of-the-year.pdf");
        let bytes = b"%PDF-1.4\n% a document's bytes\n%%EOF\n".to_vec();
        std::fs::write(&doc, &bytes).unwrap();
        let file = std::fs::File::open(&doc).unwrap();

        stand_ins.answer("pdfinfo", INFO.as_bytes(), "", 0);
        let info = poppler.info("report-of-the-year.pdf", Input::File(&file), None).await.unwrap();
        assert_eq!(info.pages, 3);
        assert_eq!(stand_ins.args("pdfinfo"), ["-enc", "UTF-8", "-"]);
        assert_eq!(stand_ins.stdin("pdfinfo"), bytes);
        poppler.info("report-of-the-year.pdf", Input::File(&file), Some(2)).await.unwrap();
        assert_eq!(stand_ins.args("pdfinfo"), ["-enc", "UTF-8", "-f", "2", "-l", "2", "-"]);
        assert_eq!(stand_ins.stdin("pdfinfo"), bytes, "each run reads the document from its start");

        stand_ins.answer("pdftotext", b"page two\n\x0cpage three\n\x0c", "", 0);
        let (pages, cut) = poppler.text("report-of-the-year.pdf", Input::File(&file), 2, 3, 1 << 20).await.unwrap();
        assert_eq!(pages, ["page two\n", "page three\n"]);
        assert!(!cut);
        assert_eq!(stand_ins.args("pdftotext"), ["-f", "2", "-l", "3", "-enc", "UTF-8", "-eol", "unix", "-", "-"]);
        assert_eq!(stand_ins.stdin("pdftotext"), bytes);

        stand_ins.answer("pdftoppm", b"\x89PNG picture", "", 0);
        let picture = poppler.picture("report-of-the-year.pdf", Input::File(&file), 2, 150, false, 1 << 20).await.unwrap();
        assert_eq!(picture, Some(Picture::Png(b"\x89PNG picture".to_vec())));
        assert_eq!(stand_ins.args("pdftoppm"), ["-f", "2", "-l", "2", "-r", "150", "-png", "-"]);
        poppler.picture("report-of-the-year.pdf", Input::File(&file), 2, 96, true, 1 << 20).await.unwrap();
        assert_eq!(stand_ins.args("pdftoppm"), ["-f", "2", "-l", "2", "-r", "96", "-jpeg", "-jpegopt", "quality=90", "-"]);

        // Bytes not stored yet go through a pipe.
        poppler.info("upload.pdf", Input::Bytes(b"%PDF-1.7 piped"), None).await.unwrap();
        assert_eq!(stand_ins.stdin("pdfinfo"), b"%PDF-1.7 piped");

        for program in ["pdfinfo", "pdftotext", "pdftoppm"] {
            for arg in stand_ins.args(program) {
                assert!(!arg.contains("report-of-the-year") && !arg.contains('/'), "{program}: {arg}");
            }
        }
    }

    #[tokio::test]
    async fn an_encrypted_a_damaged_and_a_textless_pdf_are_each_said_as_themselves() {
        let stand_ins = StandIns::new();
        let poppler = stand_ins.poppler();
        let input = || Input::Bytes(b"%PDF-1.4");

        stand_ins.answer("pdfinfo", b"", "Command Line Error: Incorrect password\n", 1);
        assert_eq!(poppler.info("a.pdf", input(), None).await, Err(DocumentRefusal::Protected { name: "a.pdf".into() }));

        stand_ins.answer("pdfinfo", b"", "Syntax Error: Couldn't find trailer dictionary\nSyntax Error: Couldn't read xref table\n", 1);
        assert_eq!(
            poppler.info("b.pdf", input(), None).await,
            Err(DocumentRefusal::Damaged {
                name: "b.pdf".into(),
                format: "PDF".into(),
                reason: "Syntax Error: Couldn't find trailer dictionary".into()
            })
        );
        stand_ins.answer("pdfinfo", b"", "", 3);
        assert_eq!(
            poppler.info("c.pdf", input(), None).await.unwrap_err().to_string(),
            "c.pdf could not be read as a PDF: pdfinfo ended with status 3 and said nothing"
        );

        // Pages without a text layer come back empty, each in its place.
        stand_ins.answer("pdftotext", b"\x0cpage two\n\x0c\x0c", "", 0);
        let (pages, _) = poppler.text("scan.pdf", input(), 1, 3, 1 << 20).await.unwrap();
        assert_eq!(pages, ["", "page two\n", ""]);

        // A reader that its processor-time bound ends, and one that faults.
        stand_ins.answer("pdftotext", b"", "", 0);
        stand_ins.then_run("pdftotext", "kill -XCPU $$\n");
        assert_eq!(
            poppler.text("long.pdf", input(), 1, 1, 1 << 20).await.unwrap_err().to_string(),
            "long.pdf was not read: the reader used more processor time than a reader is given (60 s)"
        );
        stand_ins.then_run("pdftotext", "kill -SEGV $$\n");
        let said = poppler.text("odd.pdf", input(), 1, 1, 1 << 20).await.unwrap_err().to_string();
        assert!(said.starts_with("odd.pdf was not read: the reader stopped on signal 11"), "{said}");

        // A system without the program says so, by the program's path.
        let missing = Poppler::with_programs("/nonexistent/pdfinfo", "/nonexistent/pdftotext", "/nonexistent/pdftoppm");
        assert_eq!(
            missing.info("d.pdf", input(), None).await.unwrap_err().to_string(),
            "d.pdf was not read: this system has no /nonexistent/pdfinfo; the OS image carries it"
        );
    }

    #[tokio::test]
    async fn an_answer_that_runs_past_its_bound_is_cut_there_and_the_reader_ended() {
        let stand_ins = StandIns::new();
        stand_ins.then_run("pdftoppm", "exec yes picture\n");
        let picture = stand_ins.poppler().picture("big.pdf", Input::Bytes(b"%PDF-1.4"), 1, 150, false, 4096).await.unwrap();
        assert_eq!(picture, None, "a picture past its bound is none");
        stand_ins.then_run("pdftotext", "exec yes words\n");
        let (pages, cut) = stand_ins.poppler().text("long.pdf", Input::Bytes(b"%PDF-1.4"), 1, 9, 4096).await.unwrap();
        assert!(cut);
        assert_eq!(pages.concat().len(), 4096);
    }

    /// The wall ends a reader that runs on; the paused clock moves to it at
    /// once, so the test waits on nothing.
    #[tokio::test(start_paused = true)]
    async fn a_reader_that_runs_on_is_ended_at_its_wall() {
        let stand_ins = StandIns::new();
        stand_ins.then_run("pdfinfo", "exec sleep 600\n");
        let said = stand_ins.poppler().info("slow.pdf", Input::Bytes(b"%PDF-1.4"), None).await.unwrap_err().to_string();
        assert_eq!(said, format!("slow.pdf was not read: the reader ran longer than {} s and was ended", READER_WALL.as_secs()));
    }
}
