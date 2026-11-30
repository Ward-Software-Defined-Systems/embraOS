//! The brain's own document reader, run as a child of the brain.
//!
//! The brain's binary started with [`ARG`] as its first argument is the
//! reader and nothing else (`main.rs` looks for it before the service's
//! tracing, flags and runtime exist): the request comes as JSON in its next
//! argument, the document on its stdin, and the answer leaves as JSON on
//! its stdout. The parent ([`OfficeReader`]) starts it confined
//! (`tools::confined`, the bounds of `READER_LIMITS`), so a document that
//! makes it fail, fault or run out of memory takes nothing else with it,
//! and an allocation that fails (an abort, not a panic) ends the child
//! alone.

use std::ffi::OsString;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::time::Duration;

use super::office::{self, Answer, Refusal, Rendered, Request, DOCUMENT_BYTES_MAX};
use super::{refusal_of_run, run, stopped_how, DocumentRefusal, Input, READER_LIMITS, READER_WALL};
use crate::tools::ChildLimits;

/// The first argument that starts the brain's binary as the reader.
pub const ARG: &str = "--embra-document-reader";

/// The reader: the request from `args[2]`, the document from stdin, the
/// answer to stdout. Its exit status: 0 with an answer (a refusal is one),
/// 2 for a request that does not parse, 3 when the answer cannot be written.
pub fn main(args: &[OsString]) -> i32 {
    let Some(request) = args.get(2).and_then(|a| a.to_str()).and_then(|s| serde_json::from_str::<Request>(s).ok()) else {
        eprintln!("embra-brain {ARG}: the request does not parse");
        return 2;
    };
    let mut bytes = Vec::new();
    if let Err(e) = std::io::stdin().lock().take(DOCUMENT_BYTES_MAX + 1).read_to_end(&mut bytes) {
        eprintln!("embra-brain {ARG}: the document cannot be read from stdin: {e}");
        return 2;
    }
    let answer = if bytes.len() as u64 > DOCUMENT_BYTES_MAX {
        Answer::Refused(Refusal::Bound {
            what: format!("is larger than {} MiB; a reader takes {} MiB at most (a bound against hostile files)", DOCUMENT_BYTES_MAX >> 20, DOCUMENT_BYTES_MAX >> 20),
        })
    } else {
        office::read_document(&bytes, &request)
    };
    let json = serde_json::to_vec(&answer).expect("an answer serializes");
    let mut out = std::io::stdout().lock();
    if out.write_all(&json).and_then(|()| out.flush()).is_err() {
        return 3;
    }
    0
}

/// The parent's side: the reader asked, as a child or, in a unit test of
/// the brain (which has no binary to start), in the test's own process.
pub enum OfficeReader {
    Child { program: PathBuf, limits: ChildLimits, wall: Duration },
    #[cfg(test)]
    InProcess,
}

impl OfficeReader {
    /// The reader the brain uses: its own binary. In a unit test of the
    /// brain, which has no binary of the brain's to start, the readers run
    /// in the test's process.
    pub fn system() -> Self {
        #[cfg(test)]
        {
            OfficeReader::InProcess
        }
        #[cfg(not(test))]
        {
            Self::this_binary()
        }
    }

    /// The brain's own binary, by the path the kernel ran it from.
    pub fn this_binary() -> Self {
        Self::with_program(std::env::current_exe().unwrap_or_else(|_| PathBuf::from("/usr/bin/embra-brain")))
    }

    pub fn with_program(program: impl Into<PathBuf>) -> Self {
        OfficeReader::Child { program: program.into(), limits: READER_LIMITS, wall: READER_WALL }
    }

    /// What the reader answers for the document on `input`; a refusal is
    /// named `name`.
    pub async fn ask(&self, name: &str, input: Input<'_>, request: &Request) -> Result<Rendered, DocumentRefusal> {
        let (program, limits, wall) = match self {
            OfficeReader::Child { program, limits, wall } => (program, *limits, *wall),
            #[cfg(test)]
            OfficeReader::InProcess => {
                let bytes = match input {
                    Input::Bytes(b) => b.to_vec(),
                    Input::File(f) => {
                        let mut f = f.try_clone().expect("a handle of the test's file");
                        std::io::Seek::seek(&mut f, std::io::SeekFrom::Start(0)).expect("the file's start");
                        let mut v = Vec::new();
                        f.read_to_end(&mut v).expect("the test's file reads");
                        v
                    }
                };
                return match office::read_document(&bytes, request) {
                    Answer::Read(r) => Ok(r),
                    Answer::Refused(f) => Err(f.named(name)),
                };
            }
        };
        let mut cmd = crate::tools::confined(program, limits);
        cmd.arg(ARG).arg(serde_json::to_string(request).expect("a request serializes"));
        // The text, its JSON escapes, and room for the rest of the answer.
        let max = request.stop_after.saturating_mul(2).saturating_add(1 << 20);
        let ran = run(cmd, input, max, wall).await.map_err(|e| refusal_of_run(name, program, e))?;
        if !ran.status.success() || ran.stdout_cut {
            let how = stopped_how(&ran.status, &ran.stderr).unwrap_or_else(|| {
                let said = ran.stderr.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("nothing");
                format!(
                    "ended without an answer (status {}; it said {})",
                    ran.status.code().map_or_else(|| "none".to_string(), |c| c.to_string()),
                    crate::tools::sessions::truncate_str(said, 300)
                )
            });
            return Err(DocumentRefusal::Stopped { name: name.to_string(), how });
        }
        match serde_json::from_slice::<Answer>(&ran.stdout) {
            Ok(Answer::Read(r)) => Ok(r),
            Ok(Answer::Refused(f)) => Err(f.named(name)),
            Err(e) => Err(DocumentRefusal::Stopped { name: name.to_string(), how: format!("answered with what does not parse ({e})") }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::office::{Op, Request};
    use super::*;

    #[test]
    fn the_reader_the_os_starts_is_the_brains_own_binary() {
        let OfficeReader::Child { program, limits, wall } = OfficeReader::this_binary() else { panic!("a child") };
        assert_eq!(program, std::env::current_exe().unwrap());
        assert_eq!((limits, wall), (READER_LIMITS, READER_WALL));
    }

    #[tokio::test]
    async fn the_reader_in_a_test_answers_as_the_child_does_and_names_its_refusal() {
        let docx = super::super::docx::tests::docx("<w:p><w:r><w:t>hello</w:t></w:r></w:p>");
        let request = Request { op: Op::Read, first: None, last: None, stop_after: 1 << 20 };
        let r = OfficeReader::InProcess.ask("a.docx", Input::Bytes(&docx), &request).await.unwrap();
        assert!(r.text.starts_with("hello\n"), "{}", r.text);
        assert_eq!(
            OfficeReader::InProcess.ask("notes.zip", Input::Bytes(&super::super::office::tests::zip_of(&[("a", b"b")])), &request).await,
            Err(DocumentRefusal::NotADocument { name: "notes.zip".into() })
        );
    }

    #[tokio::test]
    async fn a_reader_that_is_not_there_or_says_nothing_usable_is_said_as_itself() {
        let request = Request { op: Op::Read, first: None, last: None, stop_after: 100 };
        let missing = OfficeReader::with_program("/nonexistent/embra-brain");
        assert_eq!(
            missing.ask("a.docx", Input::Bytes(b"PK\x03\x04"), &request).await.unwrap_err().to_string(),
            "a.docx was not read: this system has no /nonexistent/embra-brain; the OS image carries it"
        );
        // A program that answers with no answer: echo writes back the
        // reader's own arguments.
        let not_a_reader = OfficeReader::with_program("/bin/echo");
        let said = not_a_reader.ask("a.docx", Input::Bytes(b"PK\x03\x04"), &request).await.unwrap_err().to_string();
        assert!(said.starts_with("a.docx was not read: the reader answered with what does not parse"), "{said}");
    }
}
