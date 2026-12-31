//! Where the updater speaks and listens. In a maintenance boot (`--console`)
//! that is the boot consoles: the serial line and the display, the prompt on
//! both, the first line typed on either answering (`BootConsole`). Otherwise
//! stdio: the brain's child, a developer's terminal. A write never fails — a
//! console that refuses one (a UART that is not there) is skipped, never a
//! panic of a print macro — and `ask` is `None` when nobody answers.
//!
//! The restore prompt lives here too: a numbered list, the number asked
//! twice, anything else reboots without restoring. No timeout: an operator
//! is at a console.

#[cfg(test)]
use std::collections::VecDeque;
use std::io::{self, Write};

use embra_boot::console::BootConsole;

use crate::snapshot::Listed;

pub enum Operator {
    Boot(Box<BootConsole>),
    Stdio,
    /// A scripted operator for the tests: the answers in order, every byte
    /// written kept.
    #[cfg(test)]
    Scripted { answers: VecDeque<String>, transcript: Vec<u8> },
}

impl Operator {
    /// The boot consoles under `--console`, stdio otherwise.
    pub fn for_console(console: bool) -> Operator {
        if console { Operator::Boot(Box::new(BootConsole::open_interactive())) } else { Operator::Stdio }
    }

    #[cfg(test)]
    pub fn scripted(answers: &[&str]) -> Operator {
        Operator::Scripted { answers: answers.iter().map(|s| s.to_string()).collect(), transcript: Vec::new() }
    }

    #[cfg(test)]
    pub fn transcript(&self) -> String {
        match self {
            Operator::Scripted { transcript, .. } => String::from_utf8_lossy(transcript).into_owned(),
            _ => String::new(),
        }
    }

    /// One line.
    pub fn line(&mut self, text: &str) {
        let _ = self.write_all(text.as_bytes());
        let _ = self.write_all(b"\n");
        let _ = self.flush();
    }

    /// `ask` with a time limit on the boot consoles (stdio waits).
    pub fn ask_timeout(&mut self, prompt: &str, timeout: std::time::Duration) -> Option<String> {
        match self {
            Operator::Boot(console) => console.prompt_line_timeout(prompt, Some(timeout)).ok().flatten(),
            _ => self.ask(prompt),
        }
    }

    /// A secret: the disk passphrase. On the boot consoles nothing typed is
    /// shown or copied (`BootConsole::prompt_secret`); on stdio (a
    /// developer's run) the line as typed, its line end taken off. Never
    /// trimmed: the spaces are the passphrase's. `None` when nobody can
    /// answer.
    pub fn ask_secret(&mut self, prompt: &str) -> Option<embra_boot::console::Secret> {
        use embra_boot::console::Secret;
        match self {
            Operator::Boot(console) => console.prompt_secret(prompt).ok().flatten(),
            Operator::Stdio => {
                let mut out = io::stdout();
                let _ = out.write_all(prompt.as_bytes());
                let _ = out.flush();
                let mut line = String::new();
                match io::stdin().read_line(&mut line) {
                    Ok(0) | Err(_) => None,
                    Ok(_) => Secret::from_line(line.as_bytes()),
                }
            }
            #[cfg(test)]
            Operator::Scripted { answers, transcript } => {
                transcript.extend_from_slice(prompt.as_bytes());
                transcript.push(b'\n');
                answers.pop_front().and_then(|a| Secret::from_line(a.as_bytes()))
            }
        }
    }

    /// A prompt and the line that answers it, trimmed; `None` when nobody can.
    pub fn ask(&mut self, prompt: &str) -> Option<String> {
        match self {
            Operator::Boot(console) => console.prompt_line(prompt).ok().flatten(),
            Operator::Stdio => {
                let mut out = io::stdout();
                let _ = out.write_all(prompt.as_bytes());
                let _ = out.flush();
                let mut line = String::new();
                match io::stdin().read_line(&mut line) {
                    Ok(0) | Err(_) => None,
                    Ok(_) => Some(line.trim().to_string()),
                }
            }
            #[cfg(test)]
            Operator::Scripted { answers, transcript } => {
                transcript.extend_from_slice(prompt.as_bytes());
                answers.pop_front()
            }
        }
    }
}

impl Write for Operator {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Operator::Boot(console) => {
                let _ = console.write_all(buf);
            }
            Operator::Stdio => {
                let _ = io::stdout().write_all(buf);
            }
            #[cfg(test)]
            Operator::Scripted { transcript, .. } => transcript.extend_from_slice(buf),
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Operator::Boot(console) => {
                let _ = console.flush();
            }
            Operator::Stdio => {
                let _ = io::stdout().flush();
            }
            #[cfg(test)]
            Operator::Scripted { .. } => {}
        }
        Ok(())
    }
}

/// `y`, `Y` or `yes` confirms; anything else, or no answer, does not.
pub fn confirmed(answer: Option<&str>) -> bool {
    matches!(answer.map(str::trim), Some("y" | "Y" | "yes"))
}

/// What the operator chose at the restore prompt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Choice {
    /// The entry of this index.
    Restore(usize),
    /// The restore that did not finish is dropped: the machine starts with
    /// what is there.
    Start,
    Nothing,
}

/// The word that drops a restore that did not finish.
const START: &str = "start";

/// The choice at the restore prompt, made twice; `unfinished` is the line
/// about a restore that did not finish, where there is one
/// (`snapshot::unfinished_restore`). The way to start the machine without a
/// restore is offered then alone: a restore that can never finish would
/// leave no other.
pub fn choose(entries: &[Listed], unfinished: Option<&str>, op: &mut Operator) -> Choice {
    op.line("embraOS — restore a backup");
    if let Some(line) = unfinished {
        op.line(&format!("  {line}"));
    }
    for (n, e) in entries.iter().enumerate() {
        let mark = if e.complete { "" } else { "   (incomplete — not restorable)" };
        op.line(&format!("  [{}] {}{}", n + 1, e.line(), mark));
    }
    let restorable = entries.iter().any(|e| e.complete);
    if entries.is_empty() {
        op.line("  no backups under the backups directory; nothing to restore");
    } else if !restorable {
        op.line("  no complete backup to restore");
    }
    let number = format!("1-{}, ", entries.len());
    let question = match (restorable, unfinished.is_some()) {
        (true, false) => format!("Restore which backup? [{number}q = reboot without restoring]: "),
        (true, true) => format!("Restore which backup? [{number}{START} = start the machine with what is there now, q = reboot]: "),
        (false, true) => format!("[{START} = start the machine with what is there now, q = reboot]: "),
        (false, false) => return Choice::Nothing,
    };
    let Some(first) = op.ask(&question) else { return Choice::Nothing };
    if unfinished.is_some() && first.trim() == START {
        op.line("The restore is dropped. What it has not put back is missing: files of STATE (the identity's seal, the keys), of the database or of the workspace.");
        let second = op.ask(&format!("Type {START} again to confirm: "));
        return if second.as_deref().map(str::trim) == Some(START) { Choice::Start } else { Choice::Nothing };
    }
    let Some(index) = parse_choice(&first, entries.len()) else { return Choice::Nothing };
    if !entries[index].complete {
        op.line(&format!("backup {} is incomplete and cannot be restored", first));
        return Choice::Nothing;
    }
    op.line(&format!(
        "This replaces STATE and DATA (the knowledge graph, the sessions, the workspace) with backup {} and keeps the other backups.",
        first
    ));
    let second = op.ask(&format!("Type {} again to confirm: ", first));
    if second.is_some_and(|second| parse_choice(&second, entries.len()) == Some(index)) { Choice::Restore(index) } else { Choice::Nothing }
}

fn parse_choice(line: &str, count: usize) -> Option<usize> {
    let n: usize = line.trim().parse().ok()?;
    (1..=count).contains(&n).then_some(n - 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entries() -> Vec<Listed> {
        vec![
            Listed { name: "2026-11-05_101200_pre-v0.24.0".into(), complete: true, archive_bytes: 298_000_000, record: None },
            Listed { name: "2026-11-01_193000_manual".into(), complete: true, archive_bytes: 240_000_000, record: None },
            Listed { name: "2026-10-30_080000_weekly".into(), complete: false, archive_bytes: 0, record: None },
        ]
    }

    #[test]
    fn the_restore_prompt_takes_a_number_twice_and_anything_else_reboots_without_restoring() {
        let mut op = Operator::scripted(&["2", "2"]);
        assert_eq!(choose(&entries(), None, &mut op), Choice::Restore(1));
        let text = op.transcript();
        assert!(text.contains("[1] 2026-11-05_101200_pre-v0.24.0"));
        assert!(text.contains("[3] 2026-10-30_080000_weekly") && text.contains("not restorable"));
        assert!(text.contains("Restore which backup? [1-3, q = reboot without restoring]: "));
        assert_eq!(choose(&entries(), None, &mut Operator::scripted(&["2", "1"])), Choice::Nothing, "a different second answer");
        assert_eq!(choose(&entries(), None, &mut Operator::scripted(&["q"])), Choice::Nothing);
        assert_eq!(choose(&entries(), None, &mut Operator::scripted(&[""])), Choice::Nothing);
        assert_eq!(choose(&entries(), None, &mut Operator::scripted(&["3", "3"])), Choice::Nothing, "an incomplete backup");
        assert_eq!(choose(&entries(), None, &mut Operator::scripted(&[])), Choice::Nothing, "nobody answers");
        assert_eq!(choose(&[], None, &mut Operator::scripted(&["1"])), Choice::Nothing);
        assert_eq!(choose(&entries(), None, &mut Operator::scripted(&["start", "start"])), Choice::Nothing, "no restore was begun");
    }

    /// While a restore has not finished the operator may put another backup
    /// in its place, or start the machine with what is there: the one way on
    /// where no backup is left that can be restored.
    #[test]
    fn a_restore_that_did_not_finish_can_be_dropped_at_the_prompt() {
        let begun = Some("The restore of \"2026-11-05_101200_pre-v0.24.0\" did not finish: STATE and DATA are partly replaced. The next normal boot runs it again.");
        let mut op = Operator::scripted(&["start", "start"]);
        assert_eq!(choose(&entries(), begun, &mut op), Choice::Start);
        let text = op.transcript();
        assert!(text.contains("\n  The restore of \"2026-11-05_101200_pre-v0.24.0\" did not finish"), "{text}");
        assert!(text.contains("[1-3, start = start the machine with what is there now, q = reboot]: "), "{text}");
        assert_eq!(choose(&entries(), begun, &mut Operator::scripted(&["start", "yes"])), Choice::Nothing, "typed once");
        assert_eq!(choose(&entries(), begun, &mut Operator::scripted(&["start"])), Choice::Nothing);
        assert_eq!(choose(&entries(), begun, &mut Operator::scripted(&["2", "2"])), Choice::Restore(1), "another backup");
        assert_eq!(choose(&entries(), begun, &mut Operator::scripted(&["q"])), Choice::Nothing);
        let mut none = Operator::scripted(&["start", "start"]);
        assert_eq!(choose(&entries()[2..], begun, &mut none), Choice::Start, "no complete backup is left");
        assert!(none.transcript().contains("no complete backup to restore") && none.transcript().contains("\n[start = start the machine"), "{}", none.transcript());
        assert_eq!(choose(&[], begun, &mut Operator::scripted(&["start", "start"])), Choice::Start);
    }

    #[test]
    fn the_apply_confirmation_takes_y_and_nothing_else() {
        assert!(confirmed(Some("y")));
        assert!(confirmed(Some("Y")));
        assert!(confirmed(Some(" yes ")));
        assert!(!confirmed(Some("n")));
        assert!(!confirmed(Some("")));
        assert!(!confirmed(Some("yes please")));
        assert!(!confirmed(None));
    }

    /// A scripted or stdio operator never fails a write; the point is that a
    /// dead console cannot end the updater through a print macro.
    #[test]
    fn a_write_to_the_operator_never_fails() {
        let mut op = Operator::scripted(&[]);
        assert!(writeln!(op, "download: 10/491 MB").is_ok());
        assert!(op.flush().is_ok());
        assert_eq!(op.transcript(), "download: 10/491 MB\n");
    }
}
