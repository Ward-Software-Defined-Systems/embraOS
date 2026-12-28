//! The one HTTPS client of the updater: blocking, with the compiled-in
//! roots and every certificate of the operator's CA bundle (`SSL_CERT_FILE`,
//! which embrad merges from the STATE drop-ins and exports to every service),
//! redirects to where a source could be itself (GitHub's release assets are
//! two hops, the second cross-origin), a connect timeout, TCP keepalive and a
//! limit on a server's silence, never on a download as a whole: the blocking
//! client's `timeout` counts for the answer's head and then for each read of
//! its body anew, and a slot image is many minutes at a slow link. A status
//! other than 200 is a failure that names it, never silence. A model's file is
//! the one body asked for from a byte on (`open_from`): 206 with the range
//! asked for, or 200 with the whole from a server that takes no range.
//!
//! What a failure says reaches the brain's log and the intelligence: it names
//! the URL that was asked without the user and the password in front of its
//! host, and no address a redirect led to.

use std::io::Read;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use embra_boot::update_source::without_credentials;
use reqwest::redirect::Policy;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const KEEPALIVE: Duration = Duration::from_secs(30);
/// How long a server may send nothing: for an answer to begin, and for each
/// further piece of its body.
const SILENCE: Duration = Duration::from_secs(60);
/// The manifest and its signature are small; a body past this is refused.
pub const SMALL_MAX: u64 = 64 * 1024;
/// How many redirects are followed, one after the other.
const REDIRECTS: usize = 10;

/// The HTTP client, and whether the request it sent last was sent on by a
/// redirect.
pub struct Client {
    http: reqwest::blocking::Client,
    sent_on: Arc<AtomicBool>,
}

impl Client {
    /// Sends one request; `named` is its URL as a failure may name it. One
    /// that was sent on fails in few words: the address is the source's
    /// choice, and a cause may name it (that a certificate is another host's
    /// does).
    fn send(&self, request: reqwest::blocking::RequestBuilder, named: &str) -> Result<reqwest::blocking::Response, String> {
        self.sent_on.store(false, Ordering::SeqCst);
        request.send().map_err(|e| {
            if !self.sent_on.load(Ordering::SeqCst) || e.is_redirect() {
                return format!("GET {named}: {}", error_chain(&e));
            }
            let what = if e.is_timeout() {
                "it did not answer in time"
            } else if e.is_connect() {
                "no connection to it could be made"
            } else {
                "the request to it failed"
            };
            format!("GET {named}: the source sent the request on to another address, and {what}")
        })
    }
}

/// The client a source at `url` is asked with.
pub fn client(url: &str) -> Result<Client, String> {
    client_that_waits(url, SILENCE)
}

/// [`client`], with its own limit on a server's silence.
fn client_that_waits(url: &str, silence: Duration) -> Result<Client, String> {
    let secure = reqwest::Url::parse(url).is_ok_and(|url| url.scheme() == "https");
    let sent_on = Arc::new(AtomicBool::new(false));
    let followed = sent_on.clone();
    let mut builder = reqwest::blocking::Client::builder()
        .user_agent(embra_tools_core::USER_AGENT)
        .redirect(Policy::custom(move |hop| match follows(secure, hop.previous().len(), hop.url()) {
            Ok(()) => {
                followed.store(true, Ordering::SeqCst);
                hop.follow()
            }
            Err(why) => hop.error(why),
        }))
        .connect_timeout(CONNECT_TIMEOUT)
        .tcp_keepalive(KEEPALIVE)
        .timeout(silence);
    if let Ok(path) = std::env::var("SSL_CERT_FILE") {
        match std::fs::read(&path) {
            Ok(pem) => match reqwest::Certificate::from_pem_bundle(&pem) {
                Ok(certs) => {
                    for c in certs {
                        builder = builder.add_root_certificate(c);
                    }
                }
                Err(e) => eprintln!("warning: the CA bundle {path} does not parse ({e}); the compiled-in roots alone are trusted"),
            },
            Err(e) => eprintln!("warning: the CA bundle {path} could not be read ({e}); the compiled-in roots alone are trusted"),
        }
    }
    let http = builder.build().map_err(|e| format!("the HTTPS client could not be built: {}", error_chain(&e)))?;
    Ok(Client { http, sent_on })
}

/// Whether a redirect is followed to `next`, which `asked` requests came
/// before: ten times, and to where the updater would fetch from by itself.
/// From a source over TLS (`secure`) it leads to TLS alone. The reason names
/// no address: it is the source's choice, and not the operator's.
fn follows(secure: bool, asked: usize, next: &reqwest::Url) -> Result<(), String> {
    if asked > REDIRECTS {
        return Err(format!("more than {REDIRECTS} redirects, one after the other"));
    }
    if secure && next.scheme() != "https" {
        return Err("an https:// source sent the request on to an address without TLS, which is not followed".to_string());
    }
    crate::source::allowed_url(next).map_err(|_| "the source sent the request on to an address that is neither https:// nor a private one, which is not followed".to_string())
}

/// The error and its causes, joined, without the URL the HTTP client names in
/// its own: the one it asked, with the source's password, or the last one a
/// redirect led to.
pub fn error_chain(e: &(dyn std::error::Error + 'static)) -> String {
    let said = |e: &(dyn std::error::Error + 'static)| {
        let text = e.to_string();
        match e.downcast_ref::<reqwest::Error>().and_then(reqwest::Error::url) {
            Some(url) => text.replace(&format!(" for url ({url})"), ""),
            None => text,
        }
    };
    let mut parts = vec![said(e)];
    let mut cur = e.source();
    while let Some(s) = cur {
        let text = said(s);
        if parts.last() != Some(&text) {
            parts.push(text);
        }
        cur = s.source();
    }
    parts.join(": ")
}

/// Why a body could not be read on: the server's silence for as long as
/// [`client`] waits, or the error's own words.
pub fn body_failure(e: &std::io::Error) -> String {
    read_failure(e, SILENCE)
}

fn read_failure(e: &std::io::Error, silence: Duration) -> String {
    match e.get_ref().and_then(|inner| inner.downcast_ref::<reqwest::Error>()) {
        Some(http) if http.is_timeout() => format!("the server sent nothing for {} s", silence.as_secs()),
        Some(http) => error_chain(http),
        None => error_chain(e),
    }
}

/// A small body whole, under `max` bytes.
pub fn get_small(client: &Client, url: &str, max: u64) -> Result<Vec<u8>, String> {
    let resp = open(client, url)?;
    let named = without_credentials(url);
    let mut body = Vec::new();
    let mut taken = resp.take(max + 1);
    taken.read_to_end(&mut body).map_err(|e| format!("GET {named}: reading the body: {}", body_failure(&e)))?;
    if body.len() as u64 > max {
        return Err(format!("GET {named}: the body is over {max} bytes"));
    }
    Ok(body)
}

/// Open a GET whose body the caller streams; the status checked first.
pub fn open(client: &Client, url: &str) -> Result<reqwest::blocking::Response, String> {
    let named = without_credentials(url);
    let resp = client.send(client.http.get(url), &named)?;
    let status = resp.status();
    if status != reqwest::StatusCode::OK {
        return Err(format!("GET {named} → HTTP {}: {}", status.as_u16(), status.canonical_reason().unwrap_or("")));
    }
    Ok(resp)
}

/// What a GET from a byte on came to.
pub enum Opened {
    /// 206: the body starts at the byte asked for and runs to the end of a
    /// file of `total` bytes.
    Rest { body: reqwest::blocking::Response, total: u64 },
    /// 200: the file from its first byte, whatever was asked (a server that
    /// takes no range answers so), with its length when the server said one.
    Whole { body: reqwest::blocking::Response, length: Option<u64> },
}

/// `bytes <start>-<end>/<total>`: the three numbers of a `Content-Range`.
fn content_range(value: &str) -> Option<(u64, u64, u64)> {
    let (range, total) = value.trim().strip_prefix("bytes ")?.split_once('/')?;
    let (start, end) = range.split_once('-')?;
    let (start, end, total): (u64, u64, u64) = (start.trim().parse().ok()?, end.trim().parse().ok()?, total.trim().parse().ok()?);
    (start <= end && end < total).then_some((start, end, total))
}

/// Open a GET of `url` from byte `from` on (`Range: bytes=<from>-`; none for
/// 0), the status checked first. A 206 has to be the rest of the file from
/// that byte: any other range is an error, never bytes written at the wrong
/// place.
pub fn open_from(client: &Client, url: &str, from: u64) -> Result<Opened, String> {
    let named = without_credentials(url);
    let mut request = client.http.get(url);
    if from > 0 {
        request = request.header(reqwest::header::RANGE, format!("bytes={from}-"));
    }
    let resp = client.send(request, &named)?;
    let status = resp.status();
    if status == reqwest::StatusCode::OK {
        let length = resp.content_length();
        return Ok(Opened::Whole { body: resp, length });
    }
    if status == reqwest::StatusCode::PARTIAL_CONTENT {
        let header = resp.headers().get(reqwest::header::CONTENT_RANGE).and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
        return match content_range(&header) {
            Some((start, end, total)) if start == from && end + 1 == total => Ok(Opened::Rest { body: resp, total }),
            _ => Err(format!("GET {named} from byte {from} → HTTP 206 with the range {header:?}, which is not the rest of the file")),
        };
    }
    Err(format!("GET {named} → HTTP {}: {}", status.as_u16(), status.canonical_reason().unwrap_or("")))
}

/// A scripted loopback server for the tests of this crate.
#[cfg(test)]
pub mod test_support {
    use std::io::{Read, Write};
    use std::sync::mpsc;

    /// One answer: a status line, headers, a body, and how much of the body
    /// is sent before the connection closes.
    pub struct Answer {
        status: &'static str,
        headers: Vec<String>,
        body: Vec<u8>,
        declared: Option<usize>,
        sent: usize,
    }

    impl Answer {
        pub fn new(status: &'static str, body: &[u8]) -> Self {
            Answer { status, headers: Vec::new(), body: body.to_vec(), declared: Some(body.len()), sent: body.len() }
        }

        pub fn header(mut self, line: String) -> Self {
            self.headers.push(line);
            self
        }

        /// The connection closes after this many bytes of the body.
        pub fn cut_after(mut self, sent: usize) -> Self {
            self.sent = sent.min(self.body.len());
            self
        }

        /// No Content-Length: the body is what comes before the connection
        /// closes.
        pub fn without_length(mut self) -> Self {
            self.declared = None;
            self
        }

        /// A Content-Length other than the body's.
        pub fn declaring(mut self, length: usize) -> Self {
            self.declared = Some(length);
            self
        }
    }

    pub type Step = Box<dyn FnOnce(&str) -> Answer + Send>;

    /// One step of a script: the answer to a request, from its head.
    pub fn step(answer: impl FnOnce(&str) -> Answer + Send + 'static) -> Step {
        Box::new(answer)
    }

    /// The byte a request's `Range: bytes=<n>-` asks from.
    pub fn range_start(head: &str) -> Option<u64> {
        head.lines().find_map(|line| {
            let line = line.to_ascii_lowercase();
            line.strip_prefix("range: bytes=").and_then(|range| range.trim_end_matches('-').parse().ok())
        })
    }

    /// Answer one connection per entry of `script`, each from the request's
    /// head, then listen no more. Returns the URL, and the heads as they
    /// came (a head is reported before its answer is written).
    pub fn serve(script: Vec<Step>) -> (String, mpsc::Receiver<String>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (seen, heads) = mpsc::channel();
        std::thread::spawn(move || {
            for answer in script {
                let Ok((mut stream, _)) = listener.accept() else { return };
                let mut head = Vec::new();
                let mut buf = [0u8; 1024];
                while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                    match stream.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => head.extend_from_slice(&buf[..n]),
                    }
                }
                let head = String::from_utf8_lossy(&head).into_owned();
                let answer = answer(&head);
                let _ = seen.send(head);
                let mut out = format!("{}\r\n", answer.status);
                for header in &answer.headers {
                    out.push_str(header);
                    out.push_str("\r\n");
                }
                if let Some(length) = answer.declared {
                    out.push_str(&format!("content-length: {length}\r\n"));
                }
                out.push_str("connection: close\r\n\r\n");
                let _ = stream.write_all(out.as_bytes());
                let _ = stream.write_all(&answer.body[..answer.sent]);
                let _ = stream.flush();
            }
        });
        (format!("http://{addr}/model.gguf"), heads)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    /// One response from a loopback listener, then the status and the body.
    fn serve_once(status_line: &str, body: &[u8]) -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let status_line = status_line.to_string();
        let body = body.to_vec();
        std::thread::spawn(move || {
            if let Ok((mut s, _)) = listener.accept() {
                let mut req = [0u8; 4096];
                let _ = s.read(&mut req);
                let _ = s.write_all(format!("{status_line}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n", body.len()).as_bytes());
                let _ = s.write_all(&body);
            }
        });
        format!("http://{addr}/embraos-x86_64-fjall.manifest.json")
    }

    /// The client a source at `url` is asked with.
    fn asking(url: &str) -> Client {
        client(url).unwrap()
    }

    /// Where a redirect may lead: from a source over TLS to TLS alone, from
    /// one on the operator's own network to a private address too, and ten
    /// times at the most.
    #[test]
    fn a_redirect_leads_to_where_a_source_could_be() {
        let to = |secure: bool, asked: usize, next: &str| follows(secure, asked, &reqwest::Url::parse(next).unwrap());
        for (secure, next) in [(true, "https://files.example/x"), (false, "https://files.example/x"), (false, "http://10.0.2.100:8080/x"), (false, "http://localhost/x")] {
            assert_eq!(to(secure, 1, next), Ok(()), "{secure} {next}");
            assert_eq!(to(secure, 10, next), Ok(()), "{secure} {next}");
            assert!(to(secure, 11, next).unwrap_err().contains("more than 10 redirects"));
        }
        for (secure, next) in [(true, "http://files.example/x"), (true, "http://10.0.2.100/x"), (true, "ftp://files.example/x"), (false, "http://files.example/x"), (false, "http://u:p@127.0.0.1/x"), (false, "ftp://10.0.2.100/x")] {
            let why = to(secure, 1, next).expect_err(next);
            assert!(why.contains("sent the request on") && !why.contains("files") && !why.contains("10.0.2.100"), "{secure} {next}: {why}");
        }
    }

    /// What a failed request says reaches the brain's log and the
    /// intelligence (`system_status`). It names the source without the user
    /// and the password in front of its host, and never the address a
    /// redirect led to: that one is the source's choice. A redirect is
    /// followed ten times, and to no address a source could not be at.
    #[test]
    fn a_failure_names_neither_the_sources_password_nor_where_a_redirect_led() {
        use test_support::{serve, step, Answer};
        let sent_on = |to: &'static str| step(move |_| Answer::new("HTTP/1.1 302 Found", b"").header(format!("location: {to}")));
        let mut script = vec![
            sent_on("ftp://chosen.example/run-this"),
            // An address of this machine that is neither private nor its loopback.
            sent_on("http://0.0.0.0:1/run-this"),
            // One that is followed, and where nothing listens.
            sent_on("http://localhost:1/run-this"),
        ];
        script.extend((0..11).map(|_| sent_on("/run-this-again")));
        script.push(step(|_| Answer::new("HTTP/1.1 404 Not Found", b"")));
        let (plain, heads) = serve(script);
        let url = plain.replacen("http://", "http://deploy:s3cret@", 1);
        let client = asking(&url);
        let said = |what: &str, failure: Option<String>| {
            let why = failure.unwrap_or_else(|| panic!("{what}: no failure"));
            for hidden in ["deploy", "s3cret", "run-this", "0.0.0.0", "chosen", "localhost"] {
                assert!(!why.contains(hidden), "{what} names {hidden}: {why}");
            }
            assert!(why.starts_with(&format!("GET {plain}")), "{what}: {why}");
            why
        };
        let small = |what: &str| said(what, get_small(&client, &url, SMALL_MAX).err());
        assert!(small("another scheme").contains("sent the request on"));
        assert!(small("an address in clear").contains("sent the request on"));
        assert!(small("a closed port").ends_with("the source sent the request on to another address, and no connection to it could be made"));
        assert!(small("a loop").contains("more than 10 redirects"));
        assert!(small("no file").contains("HTTP 404"));
        let heads: Vec<String> = heads.try_iter().collect();
        assert_eq!(heads.len(), 15, "the two that were not followed and the one that led to a closed port, ten that were with the one before them, and the last: {heads:?}");
        // The server is gone: nothing listens there any more.
        small("nothing there");
        said("nothing there, an image", open(&client, &url).err());
        said("nothing there, the rest of a file", open_from(&client, &url, 5).err());

        // One that stands inside another error is named without its URL too.
        #[derive(Debug)]
        struct Outer(reqwest::Error);
        impl std::fmt::Display for Outer {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("outer")
            }
        }
        impl std::error::Error for Outer {
            fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
                Some(&self.0)
            }
        }
        let inner = client.http.get("ftp://chosen.example/run-this").send().expect_err("no scheme of this client's");
        assert!(inner.to_string().contains("chosen"), "{inner}");
        let why = error_chain(&Outer(inner));
        assert!(why.starts_with("outer: ") && !why.contains("chosen"), "{why}");
    }

    #[test]
    fn a_status_other_than_200_is_the_failure_and_never_an_empty_body() {
        let url = serve_once("HTTP/1.1 404 Not Found", b"nope");
        let client = asking(&url);
        let err = get_small(&client, &url, SMALL_MAX).unwrap_err();
        assert!(err.contains("HTTP 404"), "{err}");
        let url = serve_once("HTTP/1.1 200 OK", b"{\"ok\":true}");
        assert_eq!(get_small(&client, &url, SMALL_MAX).unwrap(), b"{\"ok\":true}");
        let url = serve_once("HTTP/1.1 200 OK", &[b'x'; 100]);
        assert!(get_small(&client, &url, 50).unwrap_err().contains("over 50 bytes"));
    }

    /// Answer one connection with `pieces` of a body that says it is
    /// `length` bytes, `pause` apart, and then keep the connection open and
    /// say nothing more. Nothing at all is answered without a piece.
    fn trickles(length: usize, pieces: usize, pause: Duration) -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            let Ok((mut s, _)) = listener.accept() else { return };
            let mut req = [0u8; 4096];
            let _ = s.read(&mut req);
            if pieces > 0 {
                let _ = s.write_all(format!("HTTP/1.1 200 OK\r\ncontent-length: {length}\r\n\r\n").as_bytes());
            }
            for _ in 0..pieces {
                std::thread::sleep(pause);
                let _ = s.write_all(b"0123456789");
            }
            // Until the other end is gone.
            while matches!(s.read(&mut req), Ok(n) if n > 0) {}
        });
        format!("http://{addr}/embraos-x86_64-fjall.rootfs.squashfs")
    }

    /// A server that sends nothing any more and keeps the connection ends
    /// the download: an update that waits for it holds the machine, which
    /// refuses a rollback and its own restart meanwhile. The limit is on the
    /// silence and not on the download: a slow one that takes longer than
    /// the limit arrives whole.
    #[test]
    fn a_server_that_goes_silent_ends_the_download_and_a_slow_one_does_not() {
        const SILENT: Duration = Duration::from_secs(2);
        let read = |url: String| {
            let mut body = open(&client_that_waits(&url, SILENT).unwrap(), &url)?;
            let mut got = Vec::new();
            body.read_to_end(&mut got).map(|_| got.len()).map_err(|e| format!("{} bytes, then: {}", got.len(), read_failure(&e, SILENT)))
        };
        std::thread::scope(|s| {
            let slow = s.spawn(|| read(trickles(110, 11, Duration::from_millis(200))));
            let stops = s.spawn(|| read(trickles(1_000, 3, Duration::from_millis(1))));
            let mute = s.spawn(|| read(trickles(1_000, 0, Duration::ZERO)));
            assert_eq!(slow.join().unwrap(), Ok(110), "longer than the limit in all, and no pause as long");
            assert_eq!(stops.join().unwrap(), Err("30 bytes, then: the server sent nothing for 2 s".to_string()));
            assert!(mute.join().unwrap().is_err_and(|e| e.starts_with("GET http://") && e.contains("timed out")), "no answer at all");
            // A small body, a manifest's, says the same.
            let url = trickles(1_000, 3, Duration::from_millis(1));
            let small = get_small(&client_that_waits(&url, SILENT).unwrap(), &url, SMALL_MAX);
            assert!(small.as_ref().is_err_and(|e| e.ends_with("reading the body: the server sent nothing for 60 s")), "{small:?}");
        });
        assert_eq!(SILENCE, Duration::from_secs(60));
        // Another failure keeps its own words.
        assert_eq!(read_failure(&std::io::Error::other("the cable is out"), SILENT), "the cable is out");
    }

    #[test]
    fn a_content_range_is_three_numbers_that_fit() {
        assert_eq!(content_range("bytes 5-9/10"), Some((5, 9, 10)));
        assert_eq!(content_range(" bytes 0-0/1 "), Some((0, 0, 1)));
        for not_one in ["", "bytes", "5-9/10", "bytes 5-9", "bytes 9-5/10", "bytes 5-10/10", "bytes 5-9/*", "bytes */10", "bytes -5-9/10", "items 5-9/10"] {
            assert_eq!(content_range(not_one), None, "{not_one:?}");
        }
    }

    #[test]
    fn a_get_from_a_byte_on_is_the_rest_of_the_file_or_the_whole_or_an_error() {
        use test_support::{range_start, serve, step, Answer};
        let part = || Answer::new("HTTP/1.1 206 Partial Content", b"56789");
        let (url, heads) = serve(vec![
            step(move |_| part().header("content-range: bytes 5-9/10".into())),
            step(|_| Answer::new("HTTP/1.1 200 OK", b"0123456789")),
            step(|_| Answer::new("HTTP/1.1 200 OK", b"0123456789").without_length()),
            step(move |_| part().header("content-range: bytes 4-8/10".into())),
            step(move |_| part().header("content-range: bytes 5-8/10".into())),
            step(move |_| part()),
            step(|_| Answer::new("HTTP/1.1 416 Range Not Satisfiable", b"")),
        ]);
        let client = asking(&url);
        let Ok(Opened::Rest { mut body, total }) = open_from(&client, &url, 5) else {
            panic!("a 206 with the range asked for is the rest of the file");
        };
        assert_eq!(total, 10);
        let mut rest = String::new();
        body.read_to_string(&mut rest).unwrap();
        assert_eq!(rest, "56789");
        // A server that takes no range answers 200 with the whole, to a ranged request too.
        assert!(matches!(open_from(&client, &url, 5), Ok(Opened::Whole { length: Some(10), .. })));
        assert!(matches!(open_from(&client, &url, 0), Ok(Opened::Whole { length: None, .. })));
        for (from, part) in [(5, "bytes 4-8/10"), (5, "bytes 5-8/10"), (5, "the range \"\""), (5, "HTTP 416")] {
            let Err(reason) = open_from(&client, &url, from) else { panic!("{part}: taken") };
            assert!(reason.contains(part) && reason.contains(&url), "{reason}");
        }
        let heads: Vec<String> = heads.try_iter().collect();
        let asked: Vec<Option<u64>> = heads.iter().map(|h| range_start(h)).collect();
        assert_eq!(asked, [Some(5), Some(5), None, Some(5), Some(5), Some(5), Some(5)]);
        assert!(heads[0].to_ascii_lowercase().contains("user-agent: embraos/"), "{}", heads[0]);
    }
}
