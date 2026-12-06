//! The boot console: where embra-init and embrad speak to the operator before
//! a service exists.
//!
//! The kernel line names two consoles, `console=tty0` (the display) and then
//! the serial line, and the kernel writes its own messages to both. A
//! program's write to `/dev/console` reaches one of them: the last named
//! (`Documentation/admin-guide/serial-console.rst`), the serial line. So the
//! serial line alone heard embra-init and embrad, and a machine with a display
//! and no serial port — an ESXi or Hyper-V VM, bare metal — showed nothing of
//! a boot that stopped. [`BootConsole`] writes to `/dev/console` and, when the
//! display is not that console, to `/dev/tty0` as well: a boot message is on
//! both. Which one `/dev/console` is comes from `TIOCGDEV`, the device number
//! behind it; a kernel line that names the display last gets no second copy.

use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::io::AsRawFd;
use std::time::{Duration, Instant};

/// What a program's console write reaches: the last `console=` of the kernel line.
pub const CONSOLE: &str = "/dev/console";
/// The display: the active virtual terminal, fbcon's when the kernel has a framebuffer.
pub const DISPLAY: &str = "/dev/tty0";

/// The Linux virtual terminals are character devices of major 4, minors 0 to
/// 63 (`Documentation/admin-guide/devices.txt`); tty0 is the active one. The
/// serial lines are major 4 from minor 64 (ttyS), major 204 (ttyAMA) and others.
const VT_MAJOR: u32 = 4;
const VT_MINORS: u32 = 64;

/// Whether a character device is one of the virtual terminals, the display.
pub fn is_virtual_terminal(major: u32, minor: u32) -> bool {
    major == VT_MAJOR && minor < VT_MINORS
}

/// A `TIOCGDEV` answer as (major, minor): the kernel's `new_encode_dev`
/// packing (`include/linux/kdev_t.h`), which is not glibc's `dev_t`.
pub fn decode_dev(dev: u32) -> (u32, u32) {
    ((dev & 0x000f_ff00) >> 8, (dev & 0xff) | ((dev >> 12) & 0x000f_ff00))
}

/// The two consoles a boot message goes to. Every write is best effort: a
/// console that cannot be opened or written is skipped, never an error, and
/// without `/dev/console` the message goes to stderr, which the kernel
/// opened on the console for init.
pub struct BootConsole {
    console: Option<File>,
    display: Option<File>,
}

impl BootConsole {
    /// `/dev/console`, and `/dev/tty0` unless `/dev/console` is the display.
    pub fn open() -> BootConsole {
        let console = OpenOptions::new().write(true).open(CONSOLE).ok();
        let console_is_the_display = console
            .as_ref()
            .and_then(device_of)
            .is_some_and(|(major, minor)| is_virtual_terminal(major, minor));
        let display = if console_is_the_display {
            None
        } else {
            OpenOptions::new().write(true).open(DISPLAY).ok()
        };
        BootConsole { console, display }
    }

    /// The display alone, for a program whose stdio is the console already
    /// and copies to the display (embrad): `None` when `/dev/console` is the
    /// display or `/dev/tty0` cannot be opened.
    pub fn display_mirror() -> Option<File> {
        BootConsole::open().display
    }

    /// A console over the files given (tests; a caller that holds them).
    pub fn from_parts(console: Option<File>, display: Option<File>) -> BootConsole {
        BootConsole { console, display }
    }

    /// `from_parts` for a prompt: the files given are read as well.
    pub fn interactive_from_parts(console: Option<File>, display: Option<File>) -> BootConsole {
        BootConsole { console, display }
    }

    /// The consoles for a prompt: `/dev/console` and, unless it is the
    /// display, `/dev/tty0`, each opened to read and write without being
    /// taken as the controlling terminal (`O_NOCTTY`): a prompt needs
    /// `read(2)` alone, and the kernel's canonical line discipline, on by
    /// default on both, delivers a line on Enter with the echo the operator
    /// expects. A console that will not open read-write is kept write-only.
    pub fn open_interactive() -> BootConsole {
        fn read_write(path: &str) -> Option<File> {
            use std::os::unix::fs::OpenOptionsExt;
            OpenOptions::new().read(true).write(true).custom_flags(libc::O_NOCTTY).open(path).ok()
        }
        let console = read_write(CONSOLE).or_else(|| OpenOptions::new().write(true).open(CONSOLE).ok());
        let console_is_the_display = console
            .as_ref()
            .and_then(device_of)
            .is_some_and(|(major, minor)| is_virtual_terminal(major, minor));
        let display = if console_is_the_display {
            None
        } else {
            read_write(DISPLAY).or_else(|| OpenOptions::new().write(true).open(DISPLAY).ok())
        };
        BootConsole { console, display }
    }

    /// A line typed on either console. The prompt goes to both; the first
    /// complete line from either answers and is echoed on the other, so the
    /// two transcripts read the same. A console that cannot be read drops
    /// out — a UART that is not there answers EIO or never, a closed pipe
    /// EOF — and its buffered bytes count as its line at EOF. `None` when no
    /// console can answer, or when the timeout passes.
    pub fn prompt_line(&mut self, text: &str) -> io::Result<Option<String>> {
        self.prompt_line_timeout(text, None)
    }

    pub fn prompt_line_timeout(&mut self, text: &str, timeout: Option<Duration>) -> io::Result<Option<String>> {
        let _ = self.write_all(text.as_bytes());
        let _ = self.flush();
        let started = Instant::now();
        // Without /dev/console the prompt went to stderr; the answer comes
        // from stdin, the terminal of a developer's run.
        let console_fd = self.console.as_ref().map(|f| f.as_raw_fd()).unwrap_or(0);
        let mut readers: Vec<Reader> = vec![Reader { fd: console_fd, which: Which::Console, buf: String::new(), alive: true }];
        if let Some(d) = self.display.as_ref() {
            readers.push(Reader { fd: d.as_raw_fd(), which: Which::Display, buf: String::new(), alive: true });
        }
        let answer = loop {
            let live: Vec<usize> = readers.iter().enumerate().filter(|(_, r)| r.alive).map(|(i, _)| i).collect();
            if live.is_empty() {
                break None;
            }
            let wait_ms: libc::c_int = match timeout {
                None => -1,
                Some(t) => {
                    let elapsed = started.elapsed();
                    if elapsed >= t {
                        break None;
                    }
                    (t - elapsed).as_millis().min(libc::c_int::MAX as u128) as libc::c_int
                }
            };
            let mut pfds: Vec<libc::pollfd> = live.iter().map(|&i| libc::pollfd { fd: readers[i].fd, events: libc::POLLIN, revents: 0 }).collect();
            // SAFETY: `pfds` is a live array of `pfds.len()` pollfd structs for the call.
            let rc = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, wait_ms) };
            if rc < 0 {
                let e = io::Error::last_os_error();
                if e.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(e);
            }
            if rc == 0 {
                break None;
            }
            let mut found: Option<(Which, String)> = None;
            for (pfd, &i) in pfds.iter().zip(live.iter()) {
                let r = &mut readers[i];
                if pfd.revents == 0 {
                    continue;
                }
                if pfd.revents & libc::POLLIN != 0 {
                    let mut b = [0u8; 256];
                    // SAFETY: `b` is a 256-byte buffer the read may fill.
                    let n = unsafe { libc::read(r.fd, b.as_mut_ptr().cast(), b.len()) };
                    if n > 0 {
                        r.buf.push_str(&String::from_utf8_lossy(&b[..n as usize]));
                        if let Some(pos) = r.buf.find('\n') {
                            found = Some((r.which, r.buf[..pos].trim().to_string()));
                            break;
                        }
                        continue;
                    }
                    if n < 0 {
                        let e = io::Error::last_os_error();
                        if matches!(e.kind(), io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock) {
                            continue;
                        }
                    }
                    // EOF, or a console that refuses to be read (EIO): gone.
                    r.alive = false;
                } else {
                    // POLLHUP, POLLERR, POLLNVAL without data: gone.
                    r.alive = false;
                }
                if !r.alive && !r.buf.trim().is_empty() {
                    found = Some((r.which, r.buf.trim().to_string()));
                    break;
                }
            }
            if found.is_some() {
                break found;
            }
        };
        if let Some((which, line)) = &answer {
            // The kernel echoed the line where it was typed; the other
            // console gets it too, so both transcripts read the same.
            let echo = format!("{line}\n");
            match which {
                Which::Console => {
                    if let Some(d) = self.display.as_mut() {
                        let _ = d.write_all(echo.as_bytes());
                    }
                }
                Which::Display => {
                    if let Some(c) = self.console.as_mut() {
                        let _ = c.write_all(echo.as_bytes());
                    }
                }
            }
        }
        Ok(answer.map(|(_, line)| line))
    }

    /// A secret typed on either console: the disk passphrase. The prompt
    /// goes to both and the first line from either answers, as with
    /// [`BootConsole::prompt_line`], but nothing typed is shown or copied:
    /// on a terminal the echo is turned off before the prompt is written
    /// (`TCSAFLUSH`, which drops what was typed ahead) and put back on every
    /// path, and a line break alone goes to both consoles at the end. One
    /// line end is taken off and nothing else, spaces included. A line
    /// longer than [`SECRET_MAX_BYTES`] is refused and asked again. A
    /// console that is no terminal (`ENOTTY`: a pipe, a developer's run, the
    /// tests) is read as it is; one whose terminal cannot be read otherwise
    /// is not read. `None` when no console can answer.
    pub fn prompt_secret(&mut self, text: &str) -> io::Result<Option<Secret>> {
        loop {
            match self.secret_once(text)? {
                SecretLine::Typed(secret) => return Ok(Some(secret)),
                SecretLine::TooLong => self.line(SECRET_TOO_LONG),
                SecretLine::NoConsole => return Ok(None),
            }
        }
    }

    fn secret_once(&mut self, text: &str) -> io::Result<SecretLine> {
        // Without /dev/console the prompt went to stderr; the answer comes
        // from stdin, as for a line.
        let mut fds = vec![self.console.as_ref().map(|f| f.as_raw_fd()).unwrap_or(0)];
        if let Some(d) = self.display.as_ref() {
            fds.push(d.as_raw_fd());
        }
        // The echo off first, then the prompt: what is typed once the prompt
        // shows is kept, what was typed before it is dropped.
        let mut readers: Vec<SecretReader> = fds.into_iter().filter_map(SecretReader::quiet).collect();
        let _ = self.write_all(text.as_bytes());
        let _ = self.flush();
        let answer = read_secret(&mut readers);
        let _ = self.write_all(b"\n");
        let _ = self.flush();
        // Each terminal's echo back on, and what was typed meanwhile at the
        // other console dropped.
        drop(readers);
        answer
    }

    pub fn has_display(&self) -> bool {
        self.display.is_some()
    }

    /// One line, on every console this has.
    pub fn line(&mut self, text: &str) {
        let _ = self.write_all(text.as_bytes());
        let _ = self.write_all(b"\n");
        let _ = self.flush();
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Which {
    Console,
    Display,
}

/// One console a prompt listens on.
struct Reader {
    fd: std::os::unix::io::RawFd,
    which: Which,
    buf: String,
    alive: bool,
}

/// The longest secret [`BootConsole::prompt_secret`] takes: cryptsetup's
/// own limit for a passphrase.
pub const SECRET_MAX_BYTES: usize = 512;

/// What the prompt says to a line longer than [`SECRET_MAX_BYTES`].
pub const SECRET_TOO_LONG: &str = "That was longer than 512 bytes, the most a passphrase may be; nothing was taken. Type it again.";

/// A secret: its bytes alone, held in one buffer that never moves or grows,
/// and wiped when it is dropped. It has no `Display`, and its `Debug` says
/// nothing of it. The disk passphrase goes from here to cryptsetup's
/// standard input, never through an argument (`luks::command`).
pub struct Secret {
    buf: Box<[u8]>,
    len: usize,
}

impl Secret {
    /// Room for the longest secret and its line end.
    fn with_room() -> Secret {
        Secret { buf: vec![0u8; SECRET_MAX_BYTES + 2].into_boxed_slice(), len: 0 }
    }

    fn none() -> Secret {
        Secret { buf: Box::new([]), len: 0 }
    }

    /// A secret from a line someone wrote (a passphrase file of the
    /// installer's rigs): one line end taken off, as at the prompt. `None`
    /// when it is longer than [`SECRET_MAX_BYTES`].
    pub fn from_line(line: &[u8]) -> Option<Secret> {
        let len = without_line_end(line);
        if len > SECRET_MAX_BYTES {
            return None;
        }
        let mut secret = Secret::with_room();
        secret.buf[..len].copy_from_slice(&line[..len]);
        secret.len = len;
        Some(secret)
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.buf[..self.len]
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    fn wipe(&mut self) {
        wipe(&mut self.buf);
        self.len = 0;
    }
}

impl Drop for Secret {
    fn drop(&mut self) {
        self.wipe();
    }
}

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Secret(..)")
    }
}

impl PartialEq for Secret {
    fn eq(&self, other: &Secret) -> bool {
        self.as_bytes() == other.as_bytes()
    }
}

impl Eq for Secret {}

/// Zeroes a buffer with writes the compiler may not leave out.
fn wipe(buf: &mut [u8]) {
    for b in buf.iter_mut() {
        // SAFETY: `b` is a valid, aligned byte of the slice.
        unsafe { std::ptr::write_volatile(b, 0) };
    }
    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
}

/// The length of a line without one line end: `\n`, `\r\n` or `\r`.
fn without_line_end(line: &[u8]) -> usize {
    let mut len = line.len();
    if len > 0 && line[len - 1] == b'\n' {
        len -= 1;
    }
    if len > 0 && line[len - 1] == b'\r' {
        len -= 1;
    }
    len
}

enum SecretLine {
    Typed(Secret),
    TooLong,
    NoConsole,
}

/// One console a secret prompt listens on: its terminal's settings as they
/// were, put back when it is dropped, and the bytes typed so far.
struct SecretReader {
    fd: std::os::unix::io::RawFd,
    /// `None` for a console that is no terminal.
    saved: Option<libc::termios>,
    typed: Secret,
    filled: usize,
    /// More than the buffer holds was typed: the rest of the line is read
    /// and dropped, and the line refused.
    overflow: bool,
    alive: bool,
}

impl SecretReader {
    /// The console with its echo off (a terminal), or as it is (no
    /// terminal); `None` for a terminal whose settings cannot be read or set.
    fn quiet(fd: std::os::unix::io::RawFd) -> Option<SecretReader> {
        // SAFETY: an all-zero termios is a valid value for tcgetattr to fill.
        let mut was: libc::termios = unsafe { std::mem::zeroed() };
        // SAFETY: `was` lives for the call; tcgetattr writes one termios.
        let saved = if unsafe { libc::tcgetattr(fd, &mut was) } == 0 {
            let mut quiet = was;
            quiet.c_lflag &= !(libc::ECHO | libc::ECHOE | libc::ECHOK | libc::ECHONL);
            // SAFETY: `quiet` lives for the call; tcsetattr reads one termios.
            if unsafe { libc::tcsetattr(fd, libc::TCSAFLUSH, &quiet) } != 0 {
                return None;
            }
            Some(was)
        } else if io::Error::last_os_error().raw_os_error() == Some(libc::ENOTTY) {
            None
        } else {
            return None;
        };
        Some(SecretReader { fd, saved, typed: Secret::with_room(), filled: 0, overflow: false, alive: true })
    }

    /// What `poll` said of this console: an answer, or nothing yet.
    fn take(&mut self, revents: libc::c_short) -> Option<SecretLine> {
        if revents & libc::POLLIN == 0 {
            // POLLHUP, POLLERR, POLLNVAL without data: gone.
            self.alive = false;
            return self.at_end();
        }
        let n = if self.overflow {
            let mut scratch = [0u8; 256];
            // SAFETY: `scratch` is a 256-byte buffer the read may fill.
            let n = unsafe { libc::read(self.fd, scratch.as_mut_ptr().cast(), scratch.len()) };
            let ended = n > 0 && scratch[..n as usize].contains(&b'\n');
            wipe(&mut scratch);
            if ended {
                return Some(SecretLine::TooLong);
            }
            n
        } else {
            let start = self.filled;
            let room = &mut self.typed.buf[start..];
            // SAFETY: `room` is the free end of the buffer, which the read may fill.
            let n = unsafe { libc::read(self.fd, room.as_mut_ptr().cast(), room.len()) };
            if n > 0 {
                self.filled += n as usize;
                if let Some(at) = self.typed.buf[start..self.filled].iter().position(|b| *b == b'\n') {
                    return Some(self.line(start + at + 1));
                }
                if self.filled == self.typed.buf.len() {
                    self.overflow = true;
                    self.typed.wipe();
                    self.filled = 0;
                }
            }
            n
        };
        if n > 0 {
            return None;
        }
        if n < 0 && matches!(io::Error::last_os_error().kind(), io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock) {
            return None;
        }
        // EOF, or a console that refuses to be read (EIO): gone.
        self.alive = false;
        self.at_end()
    }

    /// A console that is gone: what it typed counts as its line, as at the
    /// prompt for a line.
    fn at_end(&mut self) -> Option<SecretLine> {
        if self.overflow {
            return Some(SecretLine::TooLong);
        }
        (self.filled > 0).then(|| self.line(self.filled))
    }

    /// The bytes before `end` as the answer, one line end taken off; what a
    /// read brought after the line is wiped.
    fn line(&mut self, end: usize) -> SecretLine {
        let len = without_line_end(&self.typed.buf[..end]);
        if len > SECRET_MAX_BYTES {
            self.typed.wipe();
            return SecretLine::TooLong;
        }
        wipe(&mut self.typed.buf[len..]);
        self.typed.len = len;
        SecretLine::Typed(std::mem::replace(&mut self.typed, Secret::none()))
    }
}

impl Drop for SecretReader {
    fn drop(&mut self) {
        if let Some(was) = self.saved.as_ref() {
            // SAFETY: `was` lives for the call; tcsetattr reads one termios.
            unsafe { libc::tcsetattr(self.fd, libc::TCSAFLUSH, was) };
        }
    }
}

/// The first answer of the consoles given: no wait of its own, a person
/// types a passphrase.
fn read_secret(readers: &mut [SecretReader]) -> io::Result<SecretLine> {
    loop {
        let live: Vec<usize> = readers.iter().enumerate().filter(|(_, r)| r.alive).map(|(i, _)| i).collect();
        if live.is_empty() {
            return Ok(SecretLine::NoConsole);
        }
        let mut pfds: Vec<libc::pollfd> = live.iter().map(|&i| libc::pollfd { fd: readers[i].fd, events: libc::POLLIN, revents: 0 }).collect();
        // SAFETY: `pfds` is a live array of `pfds.len()` pollfd structs for the call.
        let rc = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, -1) };
        if rc < 0 {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(e);
        }
        for (pfd, &i) in pfds.iter().zip(live.iter()) {
            if pfd.revents != 0
                && let Some(answer) = readers[i].take(pfd.revents)
            {
                return Ok(answer);
            }
        }
    }
}

impl Write for BootConsole {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self.console.as_mut() {
            Some(console) => {
                let _ = console.write_all(buf);
            }
            None => {
                let _ = io::stderr().write_all(buf);
            }
        }
        if let Some(display) = self.display.as_mut() {
            let _ = display.write_all(buf);
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        if let Some(console) = self.console.as_mut() {
            let _ = console.flush();
        }
        if let Some(display) = self.display.as_mut() {
            let _ = display.flush();
        }
        Ok(())
    }
}

/// The device number behind an open console, through `TIOCGDEV`.
#[cfg(target_os = "linux")]
fn device_of(console: &File) -> Option<(u32, u32)> {
    let mut dev: libc::c_uint = 0;
    // SAFETY: TIOCGDEV writes one unsigned int through the pointer it is
    // given, and `dev` lives for the call.
    let rc = unsafe { libc::ioctl(console.as_raw_fd(), libc::TIOCGDEV, &mut dev) };
    (rc == 0).then(|| decode_dev(dev))
}

#[cfg(not(target_os = "linux"))]
fn device_of(_console: &File) -> Option<(u32, u32)> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `new_encode_dev` (`include/linux/kdev_t.h`).
    fn encode_dev(major: u32, minor: u32) -> u32 {
        (minor & 0xff) | (major << 8) | ((minor & !0xff) << 12)
    }

    #[test]
    fn a_virtual_terminal_is_told_from_a_serial_line() {
        assert!(is_virtual_terminal(4, 0), "tty0, the active virtual terminal");
        assert!(is_virtual_terminal(4, 1), "tty1");
        assert!(is_virtual_terminal(4, 63), "tty63, the last one");
        assert!(!is_virtual_terminal(4, 64), "ttyS0");
        assert!(!is_virtual_terminal(4, 65), "ttyS1");
        assert!(!is_virtual_terminal(204, 64), "ttyAMA0");
        assert!(!is_virtual_terminal(5, 1), "/dev/console itself");
    }

    #[test]
    fn a_tiocgdev_answer_decodes_as_the_kernel_encodes_it() {
        for (major, minor) in [(4, 0), (4, 63), (4, 64), (204, 64), (259, 300), (4095, 1_048_575)] {
            assert_eq!(decode_dev(encode_dev(major, minor)), (major, minor));
        }
    }

    #[test]
    fn a_line_reaches_every_console_it_has_and_a_missing_display_is_skipped() {
        let dir = std::env::temp_dir().join(format!("embra-boot-console-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let console_path = dir.join("console");
        let display_path = dir.join("display");
        let open = |p: &std::path::Path| OpenOptions::new().create(true).append(true).open(p).unwrap();

        let mut both = BootConsole::from_parts(Some(open(&console_path)), Some(open(&display_path)));
        assert!(both.has_display());
        both.line("[embra-init] FATAL: no partition named rootfs_a");
        assert_eq!(std::fs::read_to_string(&console_path).unwrap(), "[embra-init] FATAL: no partition named rootfs_a\n");
        assert_eq!(std::fs::read_to_string(&display_path).unwrap(), "[embra-init] FATAL: no partition named rootfs_a\n");

        let mut serial_only = BootConsole::from_parts(Some(open(&console_path)), None);
        assert!(!serial_only.has_display());
        serial_only.line("second");
        assert!(std::fs::read_to_string(&console_path).unwrap().ends_with("second\n"));
        assert!(!std::fs::read_to_string(&display_path).unwrap().contains("second"));

        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod prompt_tests {
    use super::*;
    use std::os::unix::io::FromRawFd;

    /// A pipe as (reader, writer) files.
    fn pipe() -> (File, File) {
        let mut fds = [0 as libc::c_int; 2];
        // SAFETY: pipe fills the two-element array it is given.
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        // SAFETY: both descriptors are fresh and owned here once.
        unsafe { (File::from_raw_fd(fds[0]), File::from_raw_fd(fds[1])) }
    }

    #[test]
    fn a_prompt_is_answered_by_the_first_console_that_sends_a_line() {
        let (console_r, mut console_w) = pipe();
        let (display_r, mut display_w) = pipe();
        let mut both = BootConsole::interactive_from_parts(Some(console_r), Some(display_r));
        display_w.write_all(b"2\r\n").unwrap();
        assert_eq!(both.prompt_line_timeout("which? ", Some(Duration::from_secs(5))).unwrap(), Some("2".to_string()));
        console_w.write_all(b"yes\n").unwrap();
        assert_eq!(both.prompt_line_timeout("sure? ", Some(Duration::from_secs(5))).unwrap(), Some("yes".to_string()));
    }

    #[test]
    fn a_dead_console_is_skipped_and_a_line_without_newline_counts_at_eof() {
        let (console_r, console_w) = pipe();
        let (display_r, mut display_w) = pipe();
        drop(console_w); // the serial line is gone: EOF at once, nothing typed
        let mut both = BootConsole::interactive_from_parts(Some(console_r), Some(display_r));
        display_w.write_all(b"partial").unwrap();
        drop(display_w); // EOF after a line without its newline
        assert_eq!(both.prompt_line_timeout("? ", Some(Duration::from_secs(5))).unwrap(), Some("partial".to_string()));
    }

    #[test]
    fn a_prompt_with_no_live_console_returns_none_and_so_does_a_timeout() {
        let (console_r, console_w) = pipe();
        let (display_r, display_w) = pipe();
        drop(console_w);
        drop(display_w);
        let mut dead = BootConsole::interactive_from_parts(Some(console_r), Some(display_r));
        assert_eq!(dead.prompt_line_timeout("? ", Some(Duration::from_secs(5))).unwrap(), None);

        let (console_r, _console_w) = pipe();
        let (display_r, _display_w) = pipe();
        let mut silent = BootConsole::interactive_from_parts(Some(console_r), Some(display_r));
        let started = Instant::now();
        assert_eq!(silent.prompt_line_timeout("? ", Some(Duration::from_millis(150))).unwrap(), None);
        assert!(started.elapsed() < Duration::from_secs(3), "the timeout, not a hang");
    }
}

#[cfg(test)]
mod secret_tests {
    use super::*;
    use std::io::Read;
    use std::os::unix::io::FromRawFd;
    use std::time::Duration;

    /// A connected pair of sockets: (ours, theirs). No terminal: read as it is.
    fn socket_pair() -> (File, File) {
        let mut fds = [0 as libc::c_int; 2];
        // SAFETY: socketpair fills the two-element array it is given.
        assert_eq!(unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_STREAM, 0, fds.as_mut_ptr()) }, 0);
        // SAFETY: both descriptors are fresh and owned here once.
        unsafe { (File::from_raw_fd(fds[0]), File::from_raw_fd(fds[1])) }
    }

    /// A pseudo-terminal: (its master, the terminal), in the line
    /// discipline's defaults (canonical, echo on), as a console is at boot.
    fn pty() -> (File, File) {
        // SAFETY: plain calls on a fresh descriptor; ptsname_r fills the
        // buffer it is given, NUL-terminated.
        unsafe {
            let master = libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY);
            assert!(master >= 0);
            assert_eq!(libc::grantpt(master), 0);
            assert_eq!(libc::unlockpt(master), 0);
            let mut name = [0 as libc::c_char; 128];
            assert_eq!(libc::ptsname_r(master, name.as_mut_ptr(), name.len()), 0);
            let terminal = libc::open(name.as_ptr(), libc::O_RDWR | libc::O_NOCTTY);
            assert!(terminal >= 0);
            (File::from_raw_fd(master), File::from_raw_fd(terminal))
        }
    }

    fn echo_is_on(terminal: &File) -> bool {
        // SAFETY: an all-zero termios is valid for tcgetattr to fill.
        let mut t: libc::termios = unsafe { std::mem::zeroed() };
        // SAFETY: `t` lives for the call.
        assert_eq!(unsafe { libc::tcgetattr(terminal.as_raw_fd(), &mut t) }, 0);
        t.c_lflag & libc::ECHO != 0
    }

    /// What a terminal's master has to read, until `want` is in it or the
    /// deadline passes.
    fn output_until(master: &mut File, seen: &mut String, want: &str, deadline: Instant) {
        while !seen.contains(want) && Instant::now() < deadline {
            let mut pfd = libc::pollfd { fd: master.as_raw_fd(), events: libc::POLLIN, revents: 0 };
            // SAFETY: one pollfd, live for the call.
            if unsafe { libc::poll(&mut pfd, 1, 50) } > 0 {
                let mut b = [0u8; 4096];
                match master.read(&mut b) {
                    Ok(n) if n > 0 => seen.push_str(&String::from_utf8_lossy(&b[..n])),
                    _ => break,
                }
            }
        }
    }

    #[test]
    fn a_secret_is_the_first_line_of_either_console_with_its_spaces_kept_and_its_line_end_taken_off() {
        let (console, mut console_theirs) = socket_pair();
        let (display, mut display_theirs) = socket_pair();
        let mut both = BootConsole::interactive_from_parts(Some(console), Some(display));
        display_theirs.write_all(b"  open sesame now \r\n").unwrap();
        let typed = both.prompt_secret("Disk passphrase: ").unwrap().expect("a line");
        assert_eq!(typed.as_bytes(), b"  open sesame now ", "the spaces are the passphrase's");
        console_theirs.write_all(b"from the serial line\n").unwrap();
        assert_eq!(both.prompt_secret("Disk passphrase: ").unwrap().expect("a line").as_bytes(), b"from the serial line");
        // Exactly the longest is taken.
        let longest = [b'x'; SECRET_MAX_BYTES];
        console_theirs.write_all(&longest).unwrap();
        console_theirs.write_all(b"\n").unwrap();
        assert_eq!(both.prompt_secret("? ").unwrap().expect("a line").as_bytes(), &longest[..]);
        // No console left: none.
        drop((console_theirs, display_theirs));
        assert_eq!(both.prompt_secret("? ").unwrap(), None);
    }

    #[test]
    fn a_secret_is_never_written_to_the_other_console() {
        let (console, console_theirs) = socket_pair();
        let (display, mut display_theirs) = socket_pair();
        let mut both = BootConsole::interactive_from_parts(Some(console), Some(display));
        display_theirs.write_all(b"s3cret pass\n").unwrap();
        let typed = both.prompt_secret("Disk passphrase: ").unwrap().expect("a line");
        assert_eq!(typed.as_bytes(), b"s3cret pass");
        drop(both);
        for (name, mut theirs) in [("serial line", console_theirs), ("display", display_theirs)] {
            let mut shown = String::new();
            theirs.read_to_string(&mut shown).unwrap();
            assert_eq!(shown, "Disk passphrase: \n", "the {name} saw the prompt and a line break alone");
        }
    }

    #[test]
    fn a_terminals_echo_is_off_while_a_secret_is_typed_and_back_after() {
        let (mut master, terminal) = pty();
        let watch = terminal.try_clone().unwrap();
        assert!(echo_is_on(&watch), "a terminal's default");
        // Typed before the prompt: dropped, never taken for the answer. The
        // terminal's echo of it says the line discipline holds it (the flush
        // empties the line discipline, not bytes the kernel has not handed
        // to it yet, which at a console were typed microseconds before).
        master.write_all(b"typed ahead\n").unwrap();
        let mut before = String::new();
        output_until(&mut master, &mut before, "typed ahead\r\n", Instant::now() + Duration::from_secs(30));
        assert!(before.contains("typed ahead\r\n"), "{before:?}");
        let mut keys = master.try_clone().unwrap();
        let typist = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(30);
            while echo_is_on(&watch) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(1));
            }
            keys.write_all(b"the secret\n").unwrap();
            watch
        });
        let mut one = BootConsole::interactive_from_parts(Some(terminal), None);
        let typed = one.prompt_secret("Disk passphrase: ").unwrap().expect("a line");
        let watch = typist.join().unwrap();
        assert_eq!(typed.as_bytes(), b"the secret", "what was typed ahead was dropped");
        assert!(echo_is_on(&watch), "the echo is back after the answer");
        let mut seen = String::new();
        output_until(&mut master, &mut seen, "Disk passphrase: \r\n", Instant::now() + Duration::from_secs(30));
        assert!(seen.contains("Disk passphrase: \r\n"), "the prompt, then a line break alone: {seen:?}");
        assert!(!seen.contains("the secret"), "never echoed: {seen:?}");
    }

    #[test]
    fn a_secret_longer_than_512_bytes_is_refused() {
        assert!(SECRET_TOO_LONG.contains(&SECRET_MAX_BYTES.to_string()));
        assert!(Secret::from_line(&[b'y'; SECRET_MAX_BYTES]).is_some());
        assert!(Secret::from_line(&[b'y'; SECRET_MAX_BYTES + 1]).is_none());
        // At a terminal, which hands over one line a read: refused, asked
        // again, and the next line is the answer. The second line is typed
        // once the prompt shows again.
        // The master stays open here: closing it hangs the terminal up, and
        // a hang-up drops a line not read yet.
        let (master, terminal) = pty();
        let (mut screen, mut keys) = (master.try_clone().unwrap(), master.try_clone().unwrap());
        let typist = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(30);
            let mut seen = String::new();
            output_until(&mut screen, &mut seen, "Disk passphrase: ", deadline);
            let mut long = vec![b'a'; 600];
            long.push(b'\n');
            keys.write_all(&long).unwrap();
            output_until(&mut screen, &mut seen, &format!("{SECRET_TOO_LONG}\r\nDisk passphrase: "), deadline);
            keys.write_all(b"short one\n").unwrap();
            seen
        });
        let mut one = BootConsole::interactive_from_parts(Some(terminal), None);
        let typed = one.prompt_secret("Disk passphrase: ").unwrap().expect("a line");
        let seen = typist.join().unwrap();
        assert_eq!(typed.as_bytes(), b"short one");
        assert!(seen.contains(SECRET_TOO_LONG), "{seen:?}");
        assert!(!seen.contains("aaaa"), "nothing of the long line shown");
        drop(master);
        // On a socket the line fills the buffer to its last byte.
        let (console, mut theirs) = socket_pair();
        let mut serial = BootConsole::interactive_from_parts(Some(console), None);
        theirs.write_all(&[b'z'; SECRET_MAX_BYTES + 1]).unwrap();
        theirs.write_all(b"\nnext\n").unwrap();
        assert_eq!(serial.prompt_secret("? ").unwrap().expect("a line").as_bytes(), b"next");
    }

    #[test]
    fn a_secret_is_wiped_when_dropped_and_never_printed() {
        let typed = Secret::from_line(b"open sesame now\n").unwrap();
        assert_eq!(typed.as_bytes(), b"open sesame now");
        assert_eq!(format!("{typed:?}"), "Secret(..)");
        assert_eq!(typed, Secret::from_line(b"open sesame now").unwrap(), "compared by its bytes");
        // The test binary's allocator looks at this buffer as it is freed.
        watching::watch(typed.buf.as_ptr());
        drop(typed);
        assert_eq!(watching::freed(), Some(true), "every byte zero when the buffer was freed");
    }

    /// The test binary's allocator: the system's, which tells for one block
    /// whether every byte of it was zero when it was freed.
    mod watching {
        use std::alloc::{GlobalAlloc, Layout, System};
        use std::sync::atomic::{AtomicPtr, AtomicU8, Ordering};

        static WATCHED: AtomicPtr<u8> = AtomicPtr::new(std::ptr::null_mut());
        /// 0 not freed yet, 1 freed all zero, 2 freed holding a byte.
        static FREED: AtomicU8 = AtomicU8::new(0);

        pub(super) fn watch(block: *const u8) {
            FREED.store(0, Ordering::SeqCst);
            WATCHED.store(block.cast_mut(), Ordering::SeqCst);
        }

        pub(super) fn freed() -> Option<bool> {
            match FREED.load(Ordering::SeqCst) {
                1 => Some(true),
                2 => Some(false),
                _ => None,
            }
        }

        struct Watching;

        // SAFETY: every call is the system allocator's; dealloc reads the
        // block it is given before handing it back, while it is still live.
        unsafe impl GlobalAlloc for Watching {
            unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
                // SAFETY: the caller's contract, passed on.
                unsafe { System.alloc(layout) }
            }

            unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
                // SAFETY: the caller's contract, passed on.
                unsafe { System.alloc_zeroed(layout) }
            }

            unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
                // SAFETY: the caller's contract, passed on.
                unsafe { System.realloc(ptr, layout, new_size) }
            }

            unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
                if WATCHED.compare_exchange(ptr, std::ptr::null_mut(), Ordering::SeqCst, Ordering::SeqCst).is_ok() {
                    // SAFETY: the block is live until System.dealloc below,
                    // and `layout.size()` bytes long.
                    let zero = unsafe { std::slice::from_raw_parts(ptr, layout.size()) }.iter().all(|b| *b == 0);
                    FREED.store(if zero { 1 } else { 2 }, Ordering::SeqCst);
                }
                // SAFETY: the caller's contract, passed on.
                unsafe { System.dealloc(ptr, layout) }
            }
        }

        #[global_allocator]
        static ALLOCATOR: Watching = Watching;
    }
}
