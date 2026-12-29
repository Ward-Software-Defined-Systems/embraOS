//! The certificates of a file, as every program of the OS reads one that an
//! operator gave it: embrad, which writes them into the bundle git and the OS
//! updater trust, and the brain, whose own clients trust them and whose `/ca`
//! names them. One reader, so that what one of them takes the others do.

use std::io::Read as _;
use std::path::Path;

use base64::{Engine as _, engine::general_purpose::STANDARD};

const BEGIN: &str = "-----BEGIN CERTIFICATE-----";
const END: &str = "-----END CERTIFICATE-----";

/// The most bytes a file of a certificate directory may hold: room for a
/// whole store of public authorities, and none for a tarball or a log that
/// was dropped there. The build bakes none that is larger
/// (`IMPORTED_CAS_MAX_BYTES`, `scripts/lib/imported-cas.sh`).
pub const LARGEST_FILE: u64 = 1024 * 1024;

/// What a file holds.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OfFile {
    /// Each whole certificate, in DER, in the file's order.
    pub whole: Vec<Vec<u8>>,
    /// How many blocks more are named a certificate and are passed over.
    pub passed_over: usize,
    /// It holds a private key ([`holds_a_private_key`]).
    pub key: bool,
    /// It is larger than [`LARGEST_FILE`], and no certificate of it is taken.
    pub too_large: bool,
}

impl OfFile {
    /// What an operator is told of the file: nothing where every block that
    /// is named a certificate was taken.
    pub fn fault(&self) -> Option<String> {
        const READ: &str = "what is read is a line -----BEGIN CERTIFICATE-----, the base64 of one certificate, and a line -----END CERTIFICATE-----";
        if self.too_large {
            return Some(format!("it is larger than {} KiB, the most a file of certificates may hold", LARGEST_FILE / 1024));
        }
        match (self.whole.len(), self.passed_over) {
            (0, 0) => Some(format!("it holds no certificate in PEM; {READ}")),
            (0, _) => Some(format!("it holds no whole certificate; {READ}")),
            (_, 0) => None,
            (_, more) => Some(format!("{more} more block(s) of it are named a certificate and are left out; {READ}")),
        }
    }
}

/// What a file of a certificate directory gives. Of one that is too large no
/// more is read than shows it.
pub fn of_drop_in(path: &Path) -> std::io::Result<OfFile> {
    let mut file = Vec::new();
    std::fs::File::open(path)?.take(LARGEST_FILE + 1).read_to_end(&mut file)?;
    if file.len() as u64 > LARGEST_FILE {
        return Ok(OfFile { too_large: true, key: holds_a_private_key(&file), ..OfFile::default() });
    }
    Ok(of_file(&file))
}

/// The certificates of a file, whatever else stands in it: text, a key, a
/// block of another kind. A marker counts at the beginning of a line, where
/// every reader of PEM looks for it, or right behind the END of the block
/// before, as files put together without a last line break have it. Between
/// the two stands the base64 of one certificate and nothing else.
///
/// Whatever is no such block is passed over, a certificate that was commented
/// out, indented, cut or damaged, and one the root store of the OS's own
/// clients refuses: a bundle with one block git cannot read costs git all of
/// it, every public authority too, and one with a root that store refuses
/// leaves the OS updater without a client. That store does not look inside a
/// name or a date, and so damage there is not seen here either.
pub fn of_file(file: &[u8]) -> OfFile {
    // A byte that is no text stands in a comment, or in a block that is
    // passed over for it.
    let text = String::from_utf8_lossy(file);
    // An editor of Windows may begin a file with a byte order mark, which
    // nobody sees.
    let begins_a_line = |at: usize| text[..at].is_empty() || text[..at].ends_with(['\n', '\r', '\u{feff}']);
    let mut whole = Vec::new();
    for (at, _) in text.match_indices(BEGIN) {
        if !begins_a_line(at) && !text[..at].ends_with(END) {
            continue;
        }
        let from = at + BEGIN.len();
        let Some(length) = text[from..].find('-') else { break };
        let end = from + length;
        if begins_a_line(end) && text[end..].starts_with(END) {
            whole.extend(one_certificate(&text[from..end]));
        }
    }
    let named = text.split("-----BEGIN ").skip(1).filter(|rest| rest.split("-----").next().is_some_and(|label| label.ends_with("CERTIFICATE")));
    OfFile { passed_over: named.count().saturating_sub(whole.len()), whole, key: holds_a_private_key(file), too_large: false }
}

/// The one certificate of a base64 text, by the parser the root store has.
fn one_certificate(text: &str) -> Option<Vec<u8>> {
    let digits: String = text.split_ascii_whitespace().collect();
    let der = STANDARD.decode(digits).ok()?;
    webpki::anchor_from_trusted_cert(&der.as_slice().into()).is_ok().then_some(der)
}

/// One certificate as every reader takes it: its BEGIN line, its base64 in
/// lines of 64, its END line, and nothing else.
pub fn written(der: &[u8]) -> String {
    let digits = STANDARD.encode(der);
    let lines: Vec<String> = digits.as_bytes().chunks(64).map(|line| String::from_utf8_lossy(line).into_owned()).collect();
    format!("{BEGIN}\n{}\n{END}\n", lines.join("\n"))
}

/// Whether a file carries a private key in PEM. Every such label ends this
/// way, whatever the key's kind.
pub fn holds_a_private_key(file: &[u8]) -> bool {
    const LABEL: &[u8] = b"PRIVATE KEY-----";
    file.windows(LABEL.len()).any(|at| at == LABEL)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rcgen::{CertificateParams, KeyPair};

    /// A certificate as a library makes one: its text, and its DER.
    fn made(name: &str) -> (String, Vec<u8>) {
        let made = rcgen::generate_simple_self_signed(vec![name.to_string()]).unwrap().cert;
        (made.pem().replace("\r\n", "\n"), made.der().to_vec())
    }

    fn key() -> String {
        format!("-----BEGIN {0} KEY-----\nProc-Type: 4,ENCRYPTED\n\nMAEF\n-----END {0} KEY-----\n", "PRIVATE")
    }

    fn found(file: impl AsRef<[u8]>) -> (Vec<Vec<u8>>, usize) {
        let found = of_file(file.as_ref());
        (found.whole, found.passed_over)
    }

    #[test]
    fn a_files_certificates_are_its_whole_blocks() {
        let ((a_text, a), (b_text, b)) = (made("a.example"), made("b.example"));
        let a_text = a_text.as_str();
        assert_eq!(found(a_text), (vec![a.clone()], 0));
        assert_eq!(found(format!("text\n{a_text}more\n{b_text}\n")), (vec![a.clone(), b.clone()], 0));
        assert_eq!(found(a_text.trim_end().to_string() + &b_text), (vec![a.clone(), b.clone()], 0), "two files put together without the first one's last line break");
        assert_eq!(found(a_text.trim_end()), (vec![a.clone()], 0));
        assert_eq!(found(a_text.replace('\n', "\r\n")), (vec![a.clone()], 0), "line ends of either kind");
        assert_eq!(found(a_text.replacen("MII", "M\n\n  II ", 1)), (vec![a.clone()], 0), "whatever its lines were");
        assert_eq!(found([b"# caf\xe9\n", a_text.as_bytes()].concat()), (vec![a.clone()], 0), "a comment in another encoding");
        assert_eq!(found([b"\xef\xbb\xbf", a_text.as_bytes()].concat()), (vec![a.clone()], 0), "a byte order mark in front");
        assert_eq!(found(format!("{0}{a_text}{0}", key())), (vec![a], 0), "a key at either side, in the old encrypted form too");
        for none in ["", "not a certificate", &key()] {
            assert_eq!(found(none), (vec![], 0));
        }
        assert!(of_file(key().as_bytes()).key && !of_file(a_text.as_bytes()).key);
    }

    /// Whatever stands in a file beside a whole certificate, the whole one
    /// alone is taken, and the operator is told that there was more.
    #[test]
    fn a_block_that_is_not_whole_is_passed_over() {
        let ((a_text, a), (b_text, b)) = (made("a.example"), made("b.example"));
        let each_line = |begin: &str| a_text.lines().map(|line| format!("{begin}{line}\n")).collect::<String>();
        let cut = a_text.split_inclusive('\n').take(3).collect::<String>();
        let request = CertificateParams::new(vec!["a.example".to_string()]).unwrap().serialize_request(&KeyPair::generate().unwrap()).unwrap();
        // A chain in PKCS#7's envelope: a SEQUENCE that begins with its kind.
        let envelope = [0x30, 13, 6, 9, 0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 1, 7, 2, 0xa0, 0];
        let damaged = [&a[..4], &[a[4] ^ 1], &a[5..]].concat();
        for (what, beside) in [
            ("commented out", each_line("# ")),
            ("indented", each_line("  ")),
            ("without its END", cut.clone()),
            ("without its END, a key behind it", format!("{cut}{}", key())),
            ("its END commented out", a_text.replace("-----END", "# -----END")),
            ("named in a sentence", "from -----BEGIN CERTIFICATE----- to -----END CERTIFICATE-----\n".to_string()),
            ("its BEGIN behind a word", format!("root: {a_text}")),
            ("its END behind its base64", a_text.replace("\n-----END", " -----END")),
            ("empty", written(&[])),
            ("no base64", a_text.replacen("MII", "M*I", 1)),
            ("a line of it lost", a_text.split_inclusive('\n').enumerate().filter(|(n, _)| *n != 2).map(|(_, line)| line).collect()),
            ("shorter than it says", written(&a[..a.len() - 3])),
            ("more behind it", written(&[&a[..], &[5, 5, 5]].concat())),
            ("no SEQUENCE", written(&[4, 1, 5])),
            ("a SEQUENCE and no certificate", written(&[0x30, 1, 5])),
            ("a request for one", written(request.der())),
            ("a chain in an envelope", written(&envelope)),
            ("damaged inside", written(&damaged)),
            ("of OpenSSL's own kind", a_text.replace("CERTIFICATE", "TRUSTED CERTIFICATE")),
        ] {
            for file in [format!("{beside}{b_text}"), format!("{b_text}{beside}")] {
                assert_eq!(found(&file), (vec![b.clone()], 1), "{what}: {file}");
            }
            assert_eq!(found(&beside), (vec![], 1), "{what} alone");
        }
    }

    #[test]
    fn an_operator_is_told_what_a_file_lacks() {
        let (text, _) = made("a.example");
        let fault = |file: &str| of_file(file.as_bytes()).fault();
        assert_eq!(fault(&text), None);
        assert!(fault("text").unwrap().starts_with("it holds no certificate in PEM; what is read is a line -----BEGIN CERTIFICATE-----"));
        let cut = text.split_inclusive('\n').take(2).collect::<String>();
        assert!(fault(&cut).unwrap().starts_with("it holds no whole certificate; what is read is a line -----BEGIN CERTIFICATE-----"));
        assert!(fault(&format!("{text}{cut}")).unwrap().starts_with("1 more block(s) of it are named a certificate and are left out"));
    }

    /// A file of a certificate directory is read to its limit and no
    /// further, and one that is larger gives nothing and says so.
    #[test]
    fn a_file_that_is_too_large_is_none_of_certificates() {
        let (text, der) = made("a.example");
        let path = std::env::temp_dir().join(format!("embra-certificates-{}.pem", std::process::id()));
        let largest = usize::try_from(LARGEST_FILE).unwrap();
        for (length, whole) in [(largest, vec![der]), (largest + 1, vec![])] {
            std::fs::write(&path, format!("{text}{}", "#".repeat(length - text.len()))).unwrap();
            let found = of_drop_in(&path).unwrap();
            assert_eq!((found.too_large, &found.whole), (length > largest, &whole), "{length}");
            assert_eq!(found.fault().is_some_and(|fault| fault.starts_with("it is larger than 1024 KiB")), length > largest);
        }
        std::fs::remove_file(&path).unwrap();
        assert!(of_drop_in(&path).is_err());
    }

    #[test]
    fn a_certificate_is_written_as_it_is_read_back() {
        let (text, der) = made("ca.example");
        assert_eq!(written(&der), text);
        assert!(text.lines().all(|line| line.len() <= 64), "in lines of 64");
        assert_eq!(found(&text), (vec![der], 0));
    }

    /// Whatever a file holds, reading it ends in an answer: PID 1 does it at
    /// every boot.
    #[test]
    fn no_file_ends_the_program_that_reads_it() {
        let (text, der) = made("a.example");
        let whole = format!("{text}{text}").into_bytes();
        for at in 0..=whole.len() {
            of_file(&whole[..at]);
            of_file(&whole[at..]);
            for byte in [0, b'-', b'\n', 0x80, 0xff] {
                let mut changed = whole.clone();
                changed.insert(at, byte);
                of_file(&changed).fault();
            }
        }
        for at in 0..der.len() {
            for byte in [0, 0x30, 0x7f, 0x80, 0x84, 0xff] {
                let mut changed = der.clone();
                changed[at] = byte;
                of_file(written(&changed).as_bytes()).fault();
            }
        }
    }
}
