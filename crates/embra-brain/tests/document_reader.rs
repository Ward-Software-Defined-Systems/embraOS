//! The document reader as the OS starts it: the brain's own binary with the
//! reader's first argument, the request in the next, the document on stdin,
//! inside the address space a reader is given (`ulimit -v`, the 1 GiB that
//! `tools::confined` sets with `READER_LIMITS`). The unit tests read the
//! same formats in the test's own process; this proves the binary's early
//! door (`main.rs`) and that the reader fits its memory.

use std::io::{Cursor, Write};
use std::process::{Command, Stdio};

const ARG: &str = "--embra-document-reader";
/// `READER_LIMITS.address_space`, in the KiB `ulimit -v` counts.
const ADDRESS_SPACE_KIB: u64 = (1 << 30) / 1024;

fn docx(body: &str) -> Vec<u8> {
    let types = r#"<Types><Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/></Types>"#;
    let document = format!(r#"<w:document xmlns:w="w"><w:body>{body}</w:body></w:document>"#);
    let mut w = zip::ZipWriter::new(Cursor::new(Vec::new()));
    let options = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
    for (name, bytes) in [("[Content_Types].xml", types.as_bytes()), ("word/document.xml", document.as_bytes())] {
        w.start_file(name, options).unwrap();
        w.write_all(bytes).unwrap();
    }
    w.finish().unwrap().into_inner()
}

/// The reader's exit status and its answer, run under the memory bound.
fn ask(document: &[u8], request: &str) -> (Option<i32>, String) {
    let mut child = Command::new("/bin/sh")
        .arg("-c")
        .arg(format!("ulimit -v {ADDRESS_SPACE_KIB} && exec \"$0\" {ARG} \"$1\""))
        .arg(env!("CARGO_BIN_EXE_embra-brain"))
        .arg(request)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("sh runs the reader");
    child.stdin.take().unwrap().write_all(document).unwrap();
    let out = child.wait_with_output().unwrap();
    (out.status.code(), String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr))
}

#[test]
fn the_brains_binary_reads_a_document_as_its_own_child_within_a_readers_memory() {
    let read = r#"{"op":"Read","first":null,"last":null,"stop_after":1048576}"#;
    let (status, answer) = ask(&docx("<w:p><w:r><w:t>Findings &amp; notes</w:t></w:r></w:p>"), read);
    assert_eq!(status, Some(0), "{answer}");
    let answer: serde_json::Value = serde_json::from_str(&answer).expect("the answer is JSON");
    assert_eq!(answer["Read"]["format"], "docx");
    assert_eq!(answer["Read"]["text"], "Findings & notes\n");

    // A refusal is an answer too.
    let (status, answer) = ask(b"PK\x03\x04 not an archive", read);
    assert_eq!(status, Some(0), "{answer}");
    let answer: serde_json::Value = serde_json::from_str(&answer).expect("the answer is JSON");
    assert!(answer["Refused"]["Damaged"]["reason"].as_str().unwrap().contains("cannot be opened"), "{answer}");

    // A request that does not parse is no answer.
    let (status, said) = ask(b"", "{not json");
    assert_eq!(status, Some(2), "{said}");
    assert!(said.contains("the request does not parse"), "{said}");
}
