//! Documents the intelligence reads: PDF, Word, Excel, PowerPoint and
//! OpenDocument files.
//!
//! No document is parsed inside the brain's own process. A PDF goes to
//! Poppler's programs ([`pdf`]); the other formats go to the brain's own
//! reader, started again as a child. Each runs [`crate::tools::confined`]:
//! no root, no environment, the bounds of [`READER_LIMITS`], the document
//! on its stdin and never a path. A child that a hostile file brings down
//! takes nothing else with it, and one that runs on is ended at
//! [`READER_WALL`].
//!
//! What is decided here: what a file is, from its first bytes and never
//! from its name ([`container`]); the formats and their media types
//! ([`Format`]); how many readers run at once; and the words of a refusal
//! ([`DocumentRefusal`]), which reach the operator and the model alike.

pub mod child;
pub(crate) mod docx;
mod odf;
pub mod office;
pub mod pdf;
mod pptx;
pub(crate) mod sheet;

use std::io::{Seek, SeekFrom};
use std::process::{ExitStatus, Stdio};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::tools::ChildLimits;

/// How much of a file's head a container is told from: a PDF's header may
/// stand anywhere in its first KiB, as Poppler takes it (`container` says
/// when it counts there).
pub const HEAD_BYTES: usize = 1024;

/// What a reader may use. My estimates, not requirements: a document that
/// meets one is refused with the bound named.
pub const READER_LIMITS: ChildLimits = ChildLimits {
    address_space: 1 << 30,
    cpu_seconds: 60,
    open_files: 64,
    file_size: 0,
};
/// How long a reader runs, by the clock, before it is ended.
pub const READER_WALL: Duration = Duration::from_secs(90);
/// Readers at once; a third waits for one of them to end.
const READERS_AT_ONCE: usize = 2;
static READERS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(READERS_AT_ONCE);
/// What is kept of a reader's stderr; the rest is read and dropped, so a
/// child never stops on a full pipe.
const STDERR_KEPT: usize = 16 * 1024;

/// The three containers a document comes in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Container {
    /// `%PDF-` within the first KiB.
    Pdf,
    /// A ZIP archive: Office Open XML and OpenDocument.
    Zip,
    /// An OLE compound file: Excel 97–2003, and the formats refused
    /// (Word and PowerPoint 97–2003, a protected Office Open XML file).
    Ole,
}

/// The container a file's head says it is, or none. A PDF's header counts
/// at the start, and further into the first KiB (where Poppler takes it)
/// only when that KiB is not plain text: a note or a program that names
/// `%PDF-` near its start is text, and is read as text. A PDF behind a
/// prefix of plain text whose first KiB holds no other byte is taken for
/// text as well; a PDF's own bytes (the binary comment after its header,
/// its streams) are not text.
pub fn container(head: &[u8]) -> Option<Container> {
    let head = &head[..head.len().min(HEAD_BYTES)];
    if head.starts_with(b"%PDF-") || (head.windows(5).any(|w| w == b"%PDF-") && !plain_text(head)) {
        Some(Container::Pdf)
    } else if head.starts_with(b"PK\x03\x04") {
        Some(Container::Zip)
    } else if head.starts_with(&[0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1]) {
        Some(Container::Ole)
    } else {
        None
    }
}

/// A head that reads as UTF-8 without a NUL byte, as the text gate takes a
/// file (`media::text::classify_text`); a character cut by the end of the
/// window is allowed, since the window ends where it ends.
fn plain_text(head: &[u8]) -> bool {
    !head.contains(&0)
        && match std::str::from_utf8(head) {
            Ok(_) => true,
            Err(e) => e.error_len().is_none(),
        }
}

/// A format embraOS reads. A macro-enabled twin (.docm, .xlsm, .pptm) is
/// read as its base format; no macro ever runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Format {
    Pdf,
    Docx,
    Xlsx,
    Xlsb,
    Xls,
    Pptx,
    Odt,
    Ods,
    Odp,
}

impl Format {
    pub const ALL: [Format; 9] = [
        Format::Pdf,
        Format::Docx,
        Format::Xlsx,
        Format::Xlsb,
        Format::Xls,
        Format::Pptx,
        Format::Odt,
        Format::Ods,
        Format::Odp,
    ];

    /// The format as the header and a refusal name it.
    pub fn name(self) -> &'static str {
        match self {
            Format::Pdf => "PDF",
            Format::Docx => "Word document (.docx)",
            Format::Xlsx => "Excel workbook (.xlsx)",
            Format::Xlsb => "Excel binary workbook (.xlsb)",
            Format::Xls => "Excel 97–2003 workbook (.xls)",
            Format::Pptx => "PowerPoint presentation (.pptx)",
            Format::Odt => "OpenDocument text (.odt)",
            Format::Ods => "OpenDocument spreadsheet (.ods)",
            Format::Odp => "OpenDocument presentation (.odp)",
        }
    }

    /// The media type an upload of the format is recorded with.
    pub fn media_type(self) -> &'static str {
        match self {
            Format::Pdf => "application/pdf",
            Format::Docx => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
            Format::Xlsx => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
            Format::Xlsb => "application/vnd.ms-excel.sheet.binary.macroenabled.12",
            Format::Xls => "application/vnd.ms-excel",
            Format::Pptx => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
            Format::Odt => "application/vnd.oasis.opendocument.text",
            Format::Ods => "application/vnd.oasis.opendocument.spreadsheet",
            Format::Odp => "application/vnd.oasis.opendocument.presentation",
        }
    }

    /// What a range of the format counts: pages, slides or sheets. A word
    /// processor's document has no fixed pages and is read by offset.
    pub fn parts(self) -> Option<&'static str> {
        match self {
            Format::Pdf => Some("pages"),
            Format::Pptx | Format::Odp => Some("slides"),
            Format::Xlsx | Format::Xlsb | Format::Xls | Format::Ods => Some("sheets"),
            Format::Docx | Format::Odt => None,
        }
    }

    /// The extension a stored upload of the format is named with when its
    /// name gives none.
    pub fn extension(self) -> &'static str {
        match self {
            Format::Pdf => "pdf",
            Format::Docx => "docx",
            Format::Xlsx => "xlsx",
            Format::Xlsb => "xlsb",
            Format::Xls => "xls",
            Format::Pptx => "pptx",
            Format::Odt => "odt",
            Format::Ods => "ods",
            Format::Odp => "odp",
        }
    }

    /// The format a recorded media type names.
    pub fn of_media_type(media_type: &str) -> Option<Format> {
        Format::ALL.into_iter().find(|f| f.media_type() == media_type)
    }
}

/// Whether an attachment's recorded media type is a document's.
pub fn is_document_media_type(media_type: &str) -> bool {
    Format::of_media_type(media_type).is_some()
}

/// Why a document is not read, in words for the operator and the model
/// alike. `name` is the file as the caller names it: the path a tool was
/// given, or the name of an upload.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error, Serialize, Deserialize)]
pub enum DocumentRefusal {
    #[error("{name} is a Word 97–2003 document (.doc), which embraOS does not read: save it as .docx or PDF and attach it again")]
    OldWord { name: String },
    #[error("{name} is a PowerPoint 97–2003 presentation (.ppt), which embraOS does not read: save it as .pptx or PDF and attach it again")]
    OldPowerPoint { name: String },
    #[error("{name} is protected by a password; embraOS does not open protected documents. Save a copy without the password")]
    Protected { name: String },
    #[error("{name} could not be read as a {format}: {reason}")]
    Damaged { name: String, format: String, reason: String },
    #[error("{name} is not a document embraOS reads (PDF, .docx, .xlsx, .xlsb, .xls, .pptx, .odt, .ods, .odp)")]
    NotADocument { name: String },
    /// A bound against hostile files, met: `what` names it.
    #[error("{name} {what}")]
    Bound { name: String, what: String },
    /// A range of parts the document does not have.
    #[error("{name} {what}")]
    Range { name: String, what: String },
    /// The reader ended without an answer: `how` says what ended it.
    #[error("{name} was not read: the reader {how}")]
    Stopped { name: String, how: String },
    /// The reader cannot run here (a development host without Poppler).
    #[error("{name} was not read: {what}")]
    Unavailable { name: String, what: String },
}

/// The two readers: Poppler for a PDF, the brain's own for the rest.
pub struct Readers {
    pub poppler: pdf::Poppler,
    pub office: child::OfficeReader,
}

/// What a probe says of a document: its format, its count of pages,
/// slides or sheets, its title.
#[derive(Debug, Clone, PartialEq)]
pub struct Probed {
    pub format: Format,
    pub parts: Option<u32>,
    pub title: Option<String>,
}

impl Probed {
    /// The caption an upload's frame carries: "PDF, 34 pages".
    pub fn caption(&self) -> String {
        match (self.parts, self.format.parts()) {
            (Some(n), Some(kind)) => format!("{}, {}", self.format.name(), counted(n, kind)),
            _ => self.format.name().to_string(),
        }
    }
}

/// `n` of a document's parts in words, `kind` the plural `Format::parts`
/// names: "1 page", "34 pages", "1 sheet". Every count a reader or a tool
/// says goes through it: the upload's caption, `document_read`'s header and
/// its range refusals, `image_view`'s page refusal.
pub fn counted(n: u32, kind: &str) -> String {
    if n == 1 {
        format!("1 {}", kind.strip_suffix('s').unwrap_or(kind))
    } else {
        format!("{n} {kind}")
    }
}

impl Readers {
    /// The image's programs and the brain's own binary.
    pub fn system() -> Self {
        Self { poppler: pdf::Poppler::system(), office: child::OfficeReader::system() }
    }

    /// What the document on `input` is, read no further than it takes to
    /// say so, or why it is not read: a `.doc`, a `.ppt`, a protected or a
    /// damaged file.
    pub async fn probe(&self, name: &str, input: Input<'_>, container: Container) -> Result<Probed, DocumentRefusal> {
        match container {
            Container::Pdf => {
                let info = self.poppler.info(name, input, None).await?;
                Ok(Probed { format: Format::Pdf, parts: Some(info.pages), title: info.title })
            }
            Container::Zip | Container::Ole => {
                let request = office::Request { op: office::Op::Probe, first: None, last: None, stop_after: 0 };
                let r = self.office.ask(name, input, &request).await?;
                Ok(Probed { format: r.format, parts: r.parts, title: r.title })
            }
        }
    }
}

/// What a reader is handed on its stdin.
pub enum Input<'a> {
    /// An open regular file. The reader gets a handle of its own on it,
    /// at its start; it needs no permission on the file and no path.
    File(&'a std::fs::File),
    /// Bytes not stored yet (an upload being probed), through a pipe.
    Bytes(&'a [u8]),
}

/// A reader's run, ended by itself.
#[derive(Debug)]
pub struct Ran {
    pub status: ExitStatus,
    /// At most the `stdout_max` the run was given.
    pub stdout: Vec<u8>,
    /// The reader wrote more than `stdout_max`, and was ended there.
    pub stdout_cut: bool,
    /// The head of its stderr, [`STDERR_KEPT`] bytes at most.
    pub stderr: String,
}

#[derive(Debug, thiserror::Error)]
pub enum RunError {
    #[error("could not be started: {0}")]
    Spawn(std::io::Error),
    #[error("ran longer than {} s and was ended", .0.as_secs())]
    TimedOut(Duration),
    #[error("could not be talked to: {0}")]
    Io(std::io::Error),
}

/// Run a reader: `cmd` (built by [`crate::tools::confined`]) with `input`
/// on its stdin, its stdout read to `stdout_max` bytes (past that the
/// child is ended and the answer marked cut), its stderr drained beside
/// it, all within `wall`. At most [`READERS_AT_ONCE`] run at a time.
pub async fn run(
    mut cmd: tokio::process::Command,
    input: Input<'_>,
    stdout_max: usize,
    wall: Duration,
) -> Result<Ran, RunError> {
    let _permit = READERS.acquire().await.expect("the readers' semaphore is never closed");
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let bytes = match input {
        Input::File(file) => {
            let mut own = file.try_clone().map_err(RunError::Io)?;
            own.seek(SeekFrom::Start(0)).map_err(RunError::Io)?;
            cmd.stdin(Stdio::from(own));
            None
        }
        Input::Bytes(bytes) => {
            cmd.stdin(Stdio::piped());
            Some(bytes)
        }
    };
    let program = cmd.as_std().get_program().to_string_lossy().into_owned();
    let uid = crate::tools::confined_uid();
    let mut child = cmd.spawn().map_err(RunError::Spawn)?;
    // One line a reader: what ran, as whom, under which bounds.
    tracing::info!(
        target: "documents",
        program = %program,
        pid = child.id().unwrap_or(0),
        uid,
        address_space_mib = READER_LIMITS.address_space >> 20,
        cpu_seconds = READER_LIMITS.cpu_seconds,
        wall_seconds = wall.as_secs(),
        "a document reader started"
    );
    let stdin = child.stdin.take();
    let mut stdout = child.stdout.take().expect("stdout is piped");
    let mut stderr = child.stderr.take().expect("stderr is piped");
    let work = async {
        let feed = async move {
            if let (Some(mut pipe), Some(bytes)) = (stdin, bytes) {
                // A reader that ends early closes its end; that is its answer.
                let _ = pipe.write_all(bytes).await;
            }
        };
        // A stdout cut short ends the reader: one blocked on a full pipe
        // would otherwise hold the wait to the wall.
        let out = async {
            let mut buf = Vec::new();
            let read = (&mut stdout).take(stdout_max as u64 + 1).read_to_end(&mut buf).await;
            let cut = buf.len() > stdout_max;
            if cut {
                let _ = child.start_kill();
            }
            read.map(|_| (buf, cut))
        };
        let err = async {
            let mut kept = Vec::new();
            let mut chunk = [0u8; 4096];
            loop {
                match stderr.read(&mut chunk).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        let room = STDERR_KEPT.saturating_sub(kept.len());
                        kept.extend_from_slice(&chunk[..n.min(room)]);
                    }
                }
            }
            kept
        };
        let ((), out, err) = tokio::join!(feed, out, err);
        let (mut answer, cut) = out.map_err(RunError::Io)?;
        answer.truncate(stdout_max);
        let status = child.wait().await.map_err(RunError::Io)?;
        Ok::<Ran, RunError>(Ran {
            status,
            stdout: answer,
            stdout_cut: cut,
            stderr: String::from_utf8_lossy(&err).into_owned(),
        })
    };
    match tokio::time::timeout(wall, work).await {
        Ok(ran) => ran,
        // The child is dropped with the future and killed with it.
        Err(_) => Err(RunError::TimedOut(wall)),
    }
}

/// What ended a reader that a signal ended, in the words of a refusal; none
/// when it exited by itself.
pub fn stopped_how(status: &ExitStatus, stderr: &str) -> Option<String> {
    use std::os::unix::process::ExitStatusExt;
    let signal = status.signal()?;
    let memory = || format!("needed more memory than a reader is given ({} MiB)", READER_LIMITS.address_space >> 20);
    Some(match signal {
        libc::SIGXCPU => format!(
            "used more processor time than a reader is given ({} s)",
            READER_LIMITS.cpu_seconds
        ),
        libc::SIGABRT if stderr.contains("memory allocation") || stderr.contains("bad_alloc") => memory(),
        libc::SIGKILL => "was ended (SIGKILL)".to_string(),
        signal => format!(
            "stopped on signal {signal}: the file may be damaged, or need more memory than a reader is given ({} MiB)",
            READER_LIMITS.address_space >> 20
        ),
    })
}

/// A run that did not end with an answer, as a refusal of `name`.
pub fn refusal_of_run(name: &str, program: &std::path::Path, e: RunError) -> DocumentRefusal {
    match e {
        RunError::Spawn(e) if e.kind() == std::io::ErrorKind::NotFound => DocumentRefusal::Unavailable {
            name: name.to_string(),
            what: format!("this system has no {}; the OS image carries it", program.display()),
        },
        RunError::TimedOut(wall) => DocumentRefusal::Stopped {
            name: name.to_string(),
            how: format!("ran longer than {} s and was ended", wall.as_secs()),
        },
        e => DocumentRefusal::Stopped {
            name: name.to_string(),
            how: format!("{} {e}", program.display()),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_count_of_one_names_its_part_in_the_singular() {
        assert_eq!(counted(1, "pages"), "1 page");
        assert_eq!(counted(1, "sheets"), "1 sheet");
        assert_eq!(counted(1, "slides"), "1 slide");
        assert_eq!(counted(0, "slides"), "0 slides");
        assert_eq!(counted(34, "pages"), "34 pages");
    }

    #[test]
    fn a_container_is_told_by_its_first_bytes_and_never_by_its_name() {
        assert_eq!(container(b"%PDF-1.7\n%\xe2\xe3\xcf\xd3\n"), Some(Container::Pdf));
        // At the start, a header is a PDF's whatever follows it.
        assert_eq!(container(b"%PDF-1.4\nplain text after the header\n"), Some(Container::Pdf));
        // Poppler takes a header anywhere in the first KiB: behind a
        // prefix, with a PDF's binary comment after it.
        let mut late = vec![b' '; 1000];
        late.extend_from_slice(b"%PDF-1.4\n%\xe2\xe3\xcf\xd3\n");
        assert_eq!(container(&late), Some(Container::Pdf));
        let mut behind_bytes = vec![0u8, 0xff, 0x10];
        behind_bytes.extend_from_slice(b"%PDF-1.4\n");
        assert_eq!(container(&behind_bytes), Some(Container::Pdf));
        let mut too_late = vec![b' '; HEAD_BYTES];
        too_late.extend_from_slice(b"%PDF-1.4\n");
        assert_eq!(container(&too_late), None);
        assert_eq!(container(b"PK\x03\x04\x14\x00"), Some(Container::Zip));
        assert_eq!(container(&[0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1, 0]), Some(Container::Ole));
        // An empty archive, a PNG, text: none of them a document.
        assert_eq!(container(b"PK\x05\x06"), None);
        assert_eq!(container(b"\x89PNG\r\n\x1a\n"), None);
        assert_eq!(container(b"# notes\n"), None);
        assert_eq!(container(b""), None);
    }

    /// A text that names a PDF's header in its first KiB (a note on the
    /// format, a program that writes PDFs) is text: before, it was taken
    /// for a PDF, handed to Poppler and refused as a damaged one at an
    /// upload, at `/attach` and by `document_read`.
    #[test]
    fn a_text_that_names_a_pdf_header_is_text_and_not_a_pdf() {
        assert_eq!(container(b"# How a PDF begins\n\nIts first line is %PDF-1.7, then a comment of binary bytes.\n"), None);
        assert_eq!(container(b"#!/usr/bin/env python3\nHEADER = b\"%PDF-1.4\\n\"\n"), None);
        assert_eq!(container("Un PDF commence par « %PDF- ».\n".as_bytes()), None);
        // The window's last character cut in two is still text.
        let mut cut = b"%PDF- is named here; ".to_vec();
        cut.insert(0, b'#');
        cut.resize(HEAD_BYTES - 1, b'.');
        cut.extend_from_slice("é and more".as_bytes());
        assert!(std::str::from_utf8(&cut[..HEAD_BYTES]).is_err(), "the window ends inside the é");
        assert_eq!(container(&cut), None);
        // A NUL byte or a byte that is no UTF-8 makes the head a PDF's.
        assert_eq!(container(b"# a note\x00 %PDF-1.4\n"), Some(Container::Pdf));
        assert_eq!(container(b"# a note \xff %PDF-1.4\n"), Some(Container::Pdf));
    }

    #[test]
    fn every_format_has_a_name_a_media_type_and_its_parts_and_is_found_by_its_type() {
        let mut types = std::collections::HashSet::new();
        for f in Format::ALL {
            assert!(!f.name().is_empty());
            assert!(types.insert(f.media_type()), "{f:?}: its media type is its own");
            assert_eq!(Format::of_media_type(f.media_type()), Some(f));
            assert!(is_document_media_type(f.media_type()));
        }
        assert_eq!(Format::Pdf.parts(), Some("pages"));
        assert_eq!(Format::Pptx.parts(), Some("slides"));
        assert_eq!(Format::Ods.parts(), Some("sheets"));
        assert_eq!(Format::Docx.parts(), None);
        assert_eq!(Format::Odt.parts(), None);
        assert!(!is_document_media_type("text/plain"));
        assert!(!is_document_media_type("image/png"));
    }

    /// The bounds a reader runs under, as the child itself sees them: the
    /// limits, `/` as its directory, no way to more privilege, and none of
    /// the brain's environment or its descriptors.
    #[tokio::test]
    async fn a_document_child_is_held_to_its_limits() {
        // SAFETY: a copy of this process's own standard input, which goes
        // through an exec; closed once the child has run.
        let passing = unsafe { libc::dup(0) };
        let script = format!(
            "ulimit -v; ulimit -t; ulimit -f; ulimit -n; ulimit -c; pwd; \
            while IFS= read -r l; do case \"$l\" in NoNewPrivs*) echo \"$l\";; esac; done < /proc/self/status; export -p; \
            [ ! -e /proc/self/fd/{passing} ] || echo \"holds the brain's descriptor {passing}\""
        );
        let mut cmd = crate::tools::confined("/bin/sh", READER_LIMITS);
        cmd.arg("-c").arg(script);
        let ran = run(cmd, Input::Bytes(b""), 1 << 16, READER_WALL).await.unwrap();
        // SAFETY: the descriptor made above.
        unsafe { libc::close(passing) };
        assert!(ran.status.success(), "{}", ran.stderr);
        let out = String::from_utf8(ran.stdout).unwrap();
        let lines: Vec<&str> = out.lines().collect();
        assert!(!out.contains("holds the brain's"), "{out}");
        assert_eq!(&lines[..7], ["1048576", "60", "0", "64", "0", "/", "NoNewPrivs:\t1"], "{out}");
        for word in ["HOME=", "CARGO", "RUST", "USER="] {
            assert!(!out.contains(word), "the child has none of the brain's environment: {out}");
        }
    }

    /// Run as root (`sudo -E cargo test … -- --ignored`): a reader takes
    /// nobody's ids and no supplementary group.
    #[tokio::test]
    #[ignore = "needs root: the ids are dropped only when the brain runs as root"]
    async fn a_document_child_runs_as_nobody() {
        let mut cmd = crate::tools::confined("/bin/sh", READER_LIMITS);
        cmd.arg("-c").arg("PATH=/usr/bin:/bin; id -u; id -g; id -G");
        let ran = run(cmd, Input::Bytes(b""), 4096, READER_WALL).await.unwrap();
        assert_eq!(String::from_utf8_lossy(&ran.stdout), "65534\n65534\n65534\n", "{}", ran.stderr);
    }

    /// Every program a document reader starts is started by `confined`:
    /// no other builder appears in the readers' code.
    #[test]
    fn every_child_of_the_document_readers_is_confined() {
        let files = [
            ("mod.rs", include_str!("mod.rs")),
            ("pdf.rs", include_str!("pdf.rs")),
            ("child.rs", include_str!("child.rs")),
            ("office.rs", include_str!("office.rs")),
            ("docx.rs", include_str!("docx.rs")),
            ("pptx.rs", include_str!("pptx.rs")),
            ("odf.rs", include_str!("odf.rs")),
            ("sheet.rs", include_str!("sheet.rs")),
        ];
        for (file, text) in files {
            let code = text.split(concat!("mod ", "tests {")).next().unwrap();
            for builder in [concat!("subprocess", "("), concat!("Command", "::new")] {
                assert!(!code.contains(builder), "{file} starts a child by {builder}");
            }
            // An archive is opened by its central directory alone: never
            // streamed by its local headers, whose names can differ
            // (RUSTSEC-2026-0548 is of the streaming reader).
            for streamed in [concat!("ZipStream", "Reader"), concat!("read_zipfile", "_from_stream")] {
                assert!(!code.contains(streamed), "{file} streams an archive by {streamed}");
            }
        }
        assert!(include_str!("pdf.rs").contains(concat!("tools::confined", "(")));
        assert!(include_str!("child.rs").contains(concat!("tools::confined", "(")));
    }

    #[test]
    fn each_refusal_reads_as_the_operator_is_told_it() {
        let name = "report.doc".to_string();
        assert_eq!(
            DocumentRefusal::OldWord { name: name.clone() }.to_string(),
            "report.doc is a Word 97–2003 document (.doc), which embraOS does not read: save it as .docx or PDF and attach it again"
        );
        assert_eq!(
            DocumentRefusal::OldPowerPoint { name: "talk.ppt".into() }.to_string(),
            "talk.ppt is a PowerPoint 97–2003 presentation (.ppt), which embraOS does not read: save it as .pptx or PDF and attach it again"
        );
        assert_eq!(
            DocumentRefusal::Protected { name: "a.pdf".into() }.to_string(),
            "a.pdf is protected by a password; embraOS does not open protected documents. Save a copy without the password"
        );
        let not_a_document = DocumentRefusal::NotADocument { name: "x.bin".into() }.to_string();
        // The list names every format a reader takes.
        for format in Format::ALL {
            let named = if format == Format::Pdf { "PDF".to_string() } else { format!(".{}", format.extension()) };
            assert!(not_a_document.contains(&format!(" {named},")) || not_a_document.contains(&format!(" {named})")) || not_a_document.contains(&format!("({named},")), "{named}");
        }
        assert_eq!(
            not_a_document,
            "x.bin is not a document embraOS reads (PDF, .docx, .xlsx, .xlsb, .xls, .pptx, .odt, .ods, .odp)"
        );
        assert_eq!(
            DocumentRefusal::Damaged { name: "a.pdf".into(), format: "PDF".into(), reason: "Couldn't read xref table".into() }.to_string(),
            "a.pdf could not be read as a PDF: Couldn't read xref table"
        );
    }
}
