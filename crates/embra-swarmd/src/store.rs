//! The service's files on DATA: the epoch this machine is in, with its
//! sealed charter and every member's log, and what is kept of an epoch
//! that is being formed.
//!
//! ```text
//! <root>/                       0700, the service's own
//!   format                      "swarm.v1"
//!   current                     the epoch this machine is in (hex); absent for none
//!   taking-back                 an epoch taken back after this directory was lost, whose own log is
//!                               read back into it (hex, then the member that handed it); absent for
//!                               none. `current` is written in its place once that log is whole: an
//!                               older release that starts in between sees no epoch
//!   pending                     an epoch that is being formed, and the last invitations that were
//!                               declined (`Pending`); absent for none
//!   <epoch hex>/
//!     charter                   the sealed charter, written once
//!     log/<member>.log          records: a length in four bytes, then the entry; append only
//!     inbox                     what the brain acknowledged: (member, entry) records
//!     peers                     where the members were reached
//!     settled                   how far the term's leader's log is settled: the term and the mark
//!     end                       the epoch's end as a sealed ledger's statement said it, where no log
//!                               of this machine says it
//! ```
//!
//! A directory that is neither `current` nor `taking-back` is an epoch that
//! was put away here: it is never taken back. One without a charter is of an
//! epoch that never began here.
//!
//! An entry is written and synced before the service says it holds it:
//! nothing of an own entry leaves the machine before that, and a head a
//! pulse names is on disk. An entry's number is its place in its author's
//! log: it is written there or not at all, never behind a record it does
//! not follow. A whole file is written beside its place, synced and
//! renamed. A log is made shorter in two places and no other: at a start a
//! last record that was cut off is dropped, and what lies past the place
//! an entry is written at is cut (records a start read and did not take,
//! the rest of a write that failed). No key is ever written here.
//!
//! The logs are the machine's own, like a backup or a model file: they
//! are in no snapshot of the OS, since a snapshot goes back in time and a
//! member's own log must never.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use embra_swarm::node::Stored;
use embra_swarm::proto::{Charter, EntryRef, Envelope, LedgerStatement, PeerEndpoints, Peers, Pending, SealedCharter};
use embra_swarm::wire::ENVELOPE_MAX;
use prost::Message as _;

/// The word of this layout. A service that reads another word uses
/// nothing of the directory and says so: an older OS slot then stays up
/// after a rollback.
pub const FORMAT: &str = "swarm.v1";

/// The most members a charter names: a log's file is its member's number.
const MEMBERS_MAX: usize = embra_swarm::MAX_MEMBERS;
/// A record of the inbox: a member's number and an entry's.
const ACK_LEN: usize = 12;
/// Storing stops when DATA has less than this free: the updater's reserve.
pub const FREE_RESERVE: u64 = embra_boot::layout::DATA_RESERVE_MIB * embra_boot::layout::MIB;

#[derive(Debug)]
pub enum StoreError {
    /// The directory is of a layout this build does not know.
    Format(String),
    Io(io::Error),
    /// What is stored does not read: named, with the file.
    Corrupt(String),
}

impl std::fmt::Display for StoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Format(word) => write!(f, "the swarm's directory is of the layout {word:?}; this build writes {FORMAT:?} and leaves it alone"),
            Self::Io(e) => write!(f, "the swarm's directory: {e}"),
            Self::Corrupt(what) => write!(f, "the swarm's directory: {what}"),
        }
    }
}

impl From<io::Error> for StoreError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

/// Writes a whole file: beside its place, synced, renamed, and the
/// directory synced.
fn write_whole(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let dir = path.parent().unwrap_or(Path::new("."));
    let tmp = dir.join(format!(".{}.tmp-{}", path.file_name().and_then(|name| name.to_str()).unwrap_or("file"), std::process::id()));
    let written = (|| {
        let mut file = OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        fs::rename(&tmp, path)?;
        File::open(dir)?.sync_all()
    })();
    if written.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    written
}

fn remove_if_there(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Reads a log: its entries in order, and where each whole record ends.
fn read_log(path: &Path) -> io::Result<(Vec<Envelope>, Vec<u64>)> {
    let mut bytes = Vec::new();
    match File::open(path) {
        Ok(mut file) => file.read_to_end(&mut bytes)?,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok((Vec::new(), Vec::new())),
        Err(e) => return Err(e),
    };
    let (mut entries, mut ends) = (Vec::new(), Vec::new());
    let mut at = 0usize;
    while bytes.len() - at >= 4 {
        let len = u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]]) as usize;
        if len > ENVELOPE_MAX + 64 || bytes.len() - at - 4 < len {
            break;
        }
        let Ok(envelope) = Envelope::decode(&bytes[at + 4..at + 4 + len]) else { break };
        entries.push(envelope);
        at += 4 + len;
        ends.push(at as u64);
    }
    Ok((entries, ends))
}

/// The files by which a test says that DATA is full for the store at `root`,
/// or takes no write to its end.
#[cfg(test)]
pub(crate) fn full_by_a_test(root: &Path) -> PathBuf {
    root.with_extension("full")
}
#[cfg(test)]
pub(crate) fn hangs_in_a_test(root: &Path) -> PathBuf {
    root.with_extension("hangs")
}

pub struct Store {
    root: PathBuf,
    /// The epoch this machine is in: its directory, and its logs as they
    /// are opened.
    epoch: Option<PathBuf>,
    logs: Vec<Option<File>>,
    /// Where each whole record of each member's log ends, in bytes: the
    /// place of an entry is the end of the one before it.
    ends: Vec<Vec<u64>>,
    inbox: Option<File>,
}

/// Makes [`Store::seal`] fail for the store at `root`, as a disk would that
/// takes no write, while the file is there.
#[cfg(test)]
pub(crate) fn seals_nothing_in_a_test(root: &Path) -> PathBuf {
    root.with_extension("seals-nothing")
}

/// The epoch whose forming is kept, by the name its directory has.
fn formed(pending: &Pending) -> Option<String> {
    let charter = Charter::decode(pending.charter.as_slice()).ok()?;
    (charter.epoch_id.len() == 16).then(|| hex(&charter.epoch_id))
}

/// Whether the sealed charter of the epoch `pending` forms is on the disk,
/// under the epoch's name: that very one, and not the charter of an epoch that
/// had its id before and was put away.
fn began(root: &Path, name: &str, pending: &Pending) -> bool {
    let held = fs::read(root.join(name).join("charter")).ok().and_then(|bytes| SealedCharter::decode(bytes.as_slice()).ok());
    held.is_some_and(|sealed| sealed.charter == pending.charter)
}

/// What stays of it once its epoch began: the invitations that were declined.
fn declines_alone(pending: Pending) -> Option<Pending> {
    (!pending.declined.is_empty()).then(|| Pending { declined: pending.declined, ..Pending::default() })
}

impl Store {
    /// Opens the directory and reads what it holds.
    pub fn open(root: &Path) -> Result<(Self, Stored), StoreError> {
        fs::DirBuilder::new().recursive(true).mode(0o700).create(root)?;
        let format = root.join("format");
        match fs::read_to_string(&format) {
            Ok(word) if word.trim() == FORMAT => {}
            Ok(word) => return Err(StoreError::Format(word.trim().chars().take(40).collect())),
            Err(e) if e.kind() == io::ErrorKind::NotFound => write_whole(&format, format!("{FORMAT}\n").as_bytes())?,
            Err(e) => return Err(e.into()),
        }
        let mut store = Self {
            root: root.to_path_buf(),
            epoch: None,
            logs: Vec::new(),
            ends: Vec::new(),
            inbox: None,
        };
        let mut stored = Stored::default();
        match fs::read(root.join("pending")) {
            Ok(bytes) => stored.pending = Pending::decode(bytes.as_slice()).ok(),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        let mut current = match fs::read_to_string(root.join("current")) {
            Ok(word) => Some(word.trim().to_string()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(e.into()),
        };
        let taking_back = match (&current, fs::read_to_string(root.join("taking-back"))) {
            (None, Ok(line)) => Some(read_taking_back(&line).ok_or_else(|| StoreError::Corrupt("`taking-back` names no epoch".to_string()))?),
            (_, Err(e)) if e.kind() != io::ErrorKind::NotFound => return Err(e.into()),
            _ => None,
        };
        // An epoch begins as its sealed charter is on the disk; `current`
        // names it, and then what was kept of its forming is given up
        // (`seal`, `keep`). A power cut on the way left an epoch that has
        // begun, and it is this machine's, whatever `current` names still (an
        // epoch this release holds apart): taken for one that is still being
        // formed, or for none, the others went on without this machine.
        if let Some(name) = stored.pending.as_ref().and_then(formed)
            && (current.as_ref() == Some(&name) || stored.pending.as_ref().is_some_and(|pending| began(root, &name, pending)))
        {
            if current.as_ref() != Some(&name) {
                write_whole(&root.join("current"), format!("{name}\n").as_bytes())?;
                current = Some(name);
            }
            stored.pending = stored.pending.take().and_then(declines_alone);
            // The next start gives it up where this one cannot.
            if let Err(e) = store.keep(stored.pending.as_ref()) {
                tracing::warn!("what was kept of forming the epoch is on the disk still: {e}");
            }
        }
        // The charter is written behind that name (`seal_again`): without it
        // nothing was taken back yet.
        let taking_back = taking_back.filter(|(name, _)| root.join(name).join("charter").exists());
        let held = current.clone().or_else(|| taking_back.as_ref().map(|(name, _)| name.clone()));
        stored.put_away = put_away(root, held.as_deref())?;
        let Some(current) = held else { return Ok((store, stored)) };
        if current.len() != 32 || !current.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(StoreError::Corrupt("`current` names no epoch".to_string()));
        }
        stored.taking_back = taking_back.map(|(_, from)| from);
        let dir = root.join(&current);
        let charter = fs::read(dir.join("charter")).map_err(|e| StoreError::Corrupt(format!("the epoch {current} has no charter: {e}")))?;
        let sealed = SealedCharter::decode(charter.as_slice()).map_err(|e| StoreError::Corrupt(format!("the charter of the epoch {current} does not read: {e}")))?;
        let members = Charter::decode(sealed.charter.as_slice()).map(|charter| charter.members.len()).unwrap_or(0);
        if !(1..=MEMBERS_MAX).contains(&members) {
            return Err(StoreError::Corrupt(format!("the charter of the epoch {current} names {members} machines")));
        }
        for member in 0..members {
            let path = dir.join("log").join(format!("{member}.log"));
            let (entries, ends) = read_log(&path)?;
            let whole = ends.last().copied().unwrap_or(0);
            // A last record that was cut off as the machine stopped: it was
            // never said to be held.
            if fs::metadata(&path).is_ok_and(|meta| meta.len() > whole) {
                let file = OpenOptions::new().write(true).open(&path)?;
                file.set_len(whole)?;
                file.sync_all()?;
            }
            stored.logs.push(entries);
            store.ends.push(ends);
        }
        if let Ok(bytes) = fs::read(dir.join("inbox")) {
            for record in bytes.as_chunks::<ACK_LEN>().0 {
                let author = u32::from_le_bytes([record[0], record[1], record[2], record[3]]);
                let seq = u64::from_le_bytes([record[4], record[5], record[6], record[7], record[8], record[9], record[10], record[11]]);
                stored.acked.push(EntryRef { author, seq });
            }
        }
        if let Ok(bytes) = fs::read(dir.join("peers")) {
            stored.reach = Peers::decode(bytes.as_slice()).map(|peers| peers.peers).unwrap_or_default();
        }
        // A file that does not read says nothing: the machine then learns
        // what is settled from its peers, as one does that never kept it.
        if let Ok(text) = fs::read_to_string(dir.join("settled")) {
            stored.settled = read_settled(&text);
        }
        // The end this machine took from a sealed ledger, as the statement
        // said it. One that does not read says nothing: the node reads it
        // by the charter before it takes anything from it.
        if let Ok(bytes) = fs::read(dir.join("end")) {
            stored.end = LedgerStatement::decode(bytes.as_slice()).ok();
        }
        stored.sealed = Some(sealed);
        store.epoch = Some(dir);
        store.logs = (0..members).map(|_| None).collect();
        Ok((store, stored))
    }

    /// Whether DATA has room for more.
    pub fn has_room(&self) -> bool {
        #[cfg(test)]
        if full_by_a_test(&self.root).exists() {
            return false;
        }
        free_bytes(&self.root).is_none_or(|free| free >= FREE_RESERVE)
    }

    /// The epoch begins: its sealed charter is this machine's epoch from
    /// here on. What was kept of forming it goes behind this, by the lobby's
    /// word ([`Self::keep`]); the declines stay.
    /// An epoch begins once in its directory: one that was here before (it
    /// was put away) is not written over by another charter under its id,
    /// whose entries would go behind the old ones in the same files. The
    /// same sealed charter again is no second beginning.
    pub fn seal(&mut self, sealed: &SealedCharter) -> Result<(), StoreError> {
        let charter = Charter::decode(sealed.charter.as_slice()).map_err(|e| StoreError::Corrupt(format!("a charter that does not read: {e}")))?;
        if charter.epoch_id.len() != 16 || !(1..=MEMBERS_MAX).contains(&charter.members.len()) {
            return Err(StoreError::Corrupt("a charter without an epoch or without machines".to_string()));
        }
        #[cfg(test)]
        if seals_nothing_in_a_test(&self.root).exists() {
            return Err(StoreError::Io(io::Error::other("the disk takes no write in this test")));
        }
        let name = hex(&charter.epoch_id);
        let dir = self.root.join(&name);
        if fs::read(dir.join("charter")).is_ok_and(|held| held != sealed.encode_to_vec()) {
            return Err(StoreError::Corrupt(format!("the epoch {name} was here before, with another charter: no epoch begins in its place")));
        }
        fs::DirBuilder::new().recursive(true).mode(0o700).create(dir.join("log"))?;
        write_whole(&dir.join("charter"), &sealed.encode_to_vec())?;
        write_whole(&self.root.join("current"), format!("{name}\n").as_bytes())?;
        self.logs = (0..charter.members.len()).map(|_| None).collect();
        self.ends = (0..charter.members.len()).map(|_| Vec::new()).collect();
        self.inbox = None;
        self.epoch = Some(dir);
        Ok(())
    }

    /// An epoch is taken back after this directory was lost: its sealed
    /// charter is the epoch the own log is read back into, named by
    /// `taking-back` and not yet `current` ([`Self::whole`]). The charter is
    /// the last that is written, so what failed on the way is done over. A directory
    /// of the epoch that is here already is never written over.
    pub fn seal_again(&mut self, sealed: &SealedCharter, from: u32) -> Result<(), StoreError> {
        let charter = Charter::decode(sealed.charter.as_slice()).map_err(|e| StoreError::Corrupt(format!("a charter that does not read: {e}")))?;
        if charter.epoch_id.len() != 16 || !(1..=MEMBERS_MAX).contains(&charter.members.len()) {
            return Err(StoreError::Corrupt("a charter without an epoch or without machines".to_string()));
        }
        let name = hex(&charter.epoch_id);
        let dir = self.root.join(&name);
        if dir.join("charter").exists() {
            return Err(StoreError::Corrupt(format!("the epoch {name} is here already: it is not taken back")));
        }
        fs::DirBuilder::new().recursive(true).mode(0o700).create(dir.join("log"))?;
        write_whole(&self.root.join("taking-back"), format!("{name} {from}\n").as_bytes())?;
        write_whole(&dir.join("charter"), &sealed.encode_to_vec())?;
        self.logs = (0..charter.members.len()).map(|_| None).collect();
        self.ends = (0..charter.members.len()).map(|_| Vec::new()).collect();
        self.inbox = None;
        self.epoch = Some(dir);
        Ok(())
    }

    /// The epoch taken back is whole: it is this machine's epoch from here
    /// on.
    pub fn whole(&mut self) -> Result<(), StoreError> {
        let Some(name) = self.epoch.as_ref().and_then(|dir| dir.file_name()).and_then(|name| name.to_str()).map(str::to_string) else { return Ok(()) };
        write_whole(&self.root.join("current"), format!("{name}\n").as_bytes())?;
        remove_if_there(&self.root.join("taking-back"))?;
        Ok(File::open(&self.root)?.sync_all()?)
    }

    /// Writes entry `seq` of `author`'s log at its place and syncs it. An
    /// entry is the next of its log, or takes the place of what a start
    /// read there and did not take; an entry past the next one is refused
    /// and nothing of it is written, since the one before it is missing.
    /// What lies in the file past the entry's place is cut first: it was
    /// never said to be held. An entry that could not be written whole is
    /// cut back to its place, so the same entry can be written again.
    pub fn append(&mut self, author: usize, seq: u64, envelope: &Envelope) -> Result<(), StoreError> {
        #[cfg(test)]
        while hangs_in_a_test(&self.root).exists() {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let Some(dir) = &self.epoch else { return Err(StoreError::Corrupt("an entry for no epoch".to_string())) };
        let (Some(slot), Some(ends)) = (self.logs.get_mut(author), self.ends.get_mut(author)) else {
            return Err(StoreError::Corrupt(format!("an entry of machine {author}, which the charter does not name")));
        };
        let held = ends.len() as u64;
        if seq == 0 || seq > held + 1 {
            return Err(StoreError::Corrupt(format!("entry {seq} of machine {author} is not the next of its log here, which holds {held}: it is not written")));
        }
        // Where the entry before it ends.
        let before = (seq - 1) as usize;
        let at = if before == 0 { 0 } else { ends[before - 1] };
        let file = match slot {
            Some(file) => file,
            None => slot.insert(OpenOptions::new().write(true).create(true).truncate(false).mode(0o600).open(dir.join("log").join(format!("{author}.log")))?),
        };
        ends.truncate(before);
        if file.metadata()?.len() > at {
            file.set_len(at)?;
        }
        let body = envelope.encode_to_vec();
        let mut record = Vec::with_capacity(4 + body.len());
        record.extend_from_slice(&(body.len() as u32).to_le_bytes());
        record.extend_from_slice(&body);
        let written = (|| {
            file.seek(SeekFrom::Start(at))?;
            file.write_all(&record)?;
            file.sync_data()
        })();
        if let Err(e) = written {
            // What reached the file of it is no record: the log ends where
            // it did. A cut that fails too is made at the next write here.
            let _ = file.set_len(at).and_then(|()| file.sync_data());
            return Err(e.into());
        }
        ends.push(at + record.len() as u64);
        Ok(())
    }

    /// The brain took an entry. The inbox is whole records, each added at
    /// its end.
    pub fn acked(&mut self, at: EntryRef) -> Result<(), StoreError> {
        let Some(dir) = &self.epoch else { return Ok(()) };
        let file = match &mut self.inbox {
            Some(file) => file,
            None => self.inbox.insert(OpenOptions::new().append(true).create(true).mode(0o600).open(dir.join("inbox"))?),
        };
        // What lies past the last whole record is no record: one that was
        // cut off as the machine stopped, or as DATA was full. It is cut
        // first, or every record after it is read at the wrong place.
        let len = file.metadata()?.len();
        let whole = len - len % ACK_LEN as u64;
        if len != whole {
            file.set_len(whole)?;
        }
        let mut record = [0u8; ACK_LEN];
        record[..4].copy_from_slice(&at.author.to_le_bytes());
        record[4..].copy_from_slice(&at.seq.to_le_bytes());
        if let Err(e) = file.write_all(&record).and_then(|()| file.sync_data()) {
            // A cut that fails too is made before the next record.
            let _ = file.set_len(whole).and_then(|()| file.sync_data());
            return Err(e.into());
        }
        Ok(())
    }

    /// Where the epoch's members were reached.
    pub fn reach(&mut self, peers: &[PeerEndpoints]) -> Result<(), StoreError> {
        let Some(dir) = &self.epoch else { return Ok(()) };
        Ok(write_whole(&dir.join("peers"), &Peers { peers: peers.to_vec() }.encode_to_vec())?)
    }

    /// How far the term's leader's log is settled as this machine knows
    /// it: one line, the term and the mark. The next start takes the
    /// epoch up from there, so an epoch that was over is over and a
    /// machine that was removed is no member, whoever is left to say so.
    pub fn settled(&mut self, term: u64, mark: u64) -> Result<(), StoreError> {
        let Some(dir) = &self.epoch else { return Ok(()) };
        Ok(write_whole(&dir.join("settled"), format!("{term} {mark}\n").as_bytes())?)
    }

    /// The epoch's end as this machine took it from a sealed ledger's
    /// statement: the next start holds the epoch as over from its first
    /// word, whoever is left to say so. No log of this machine says that
    /// end, so the `settled` file does not carry it.
    pub fn end(&mut self, statement: &LedgerStatement) -> Result<(), StoreError> {
        let Some(dir) = &self.epoch else { return Ok(()) };
        Ok(write_whole(&dir.join("end"), &statement.encode_to_vec())?)
    }

    /// Keeps what is to outlast a restart of an epoch that is being
    /// formed, or forgets it.
    pub fn keep(&mut self, pending: Option<&Pending>) -> Result<(), StoreError> {
        let path = self.root.join("pending");
        match pending {
            Some(pending) => Ok(write_whole(&path, &pending.encode_to_vec())?),
            None => Ok(remove_if_there(&path)?),
        }
    }

    /// The epoch was put away: this machine is in none. Its directory
    /// stays, as the record. What was kept of its forming and could not be
    /// given up goes first: with it there, the next start would hold the
    /// epoch as one that has just begun.
    pub fn close(&mut self) -> Result<(), StoreError> {
        let own = self.epoch.as_ref().and_then(|dir| dir.file_name()).and_then(|name| name.to_str());
        if let Ok(bytes) = fs::read(self.root.join("pending"))
            && let Ok(pending) = Pending::decode(bytes.as_slice())
            && formed(&pending).is_some_and(|name| Some(name.as_str()) == own)
        {
            self.keep(declines_alone(pending).as_ref())?;
        }
        self.logs.clear();
        self.ends.clear();
        self.inbox = None;
        self.epoch = None;
        remove_if_there(&self.root.join("current"))?;
        remove_if_there(&self.root.join("taking-back"))?;
        Ok(File::open(&self.root)?.sync_all()?)
    }
}

/// The epoch of `taking-back` and the member that handed it.
fn read_taking_back(line: &str) -> Option<(String, u32)> {
    let mut words = line.split_ascii_whitespace();
    let name = words.next().filter(|name| name.len() == 32 && name.bytes().all(|b| b.is_ascii_hexdigit()))?.to_string();
    let from = words.next()?.parse().ok()?;
    words.next().is_none().then_some((name, from))
}

/// The ids of the epochs whose directories are here, but the one held. A
/// directory without a charter is of an epoch that never began here.
fn put_away(root: &Path, held: Option<&str>) -> io::Result<Vec<Vec<u8>>> {
    let mut ids = Vec::new();
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if name.len() != 32 || !name.bytes().all(|b| b.is_ascii_hexdigit()) || Some(name) == held || !entry.file_type()?.is_dir() || !entry.path().join("charter").exists() {
            continue;
        }
        if let Ok(id) = (0..16).map(|at| u8::from_str_radix(&name[2 * at..2 * at + 2], 16)).collect::<Result<Vec<u8>, _>>() {
            ids.push(id);
        }
    }
    ids.sort();
    Ok(ids)
}

/// The term and the mark of the `settled` file: two numbers and nothing
/// else.
fn read_settled(text: &str) -> Option<(u64, u64)> {
    let mut words = text.split_ascii_whitespace();
    let pair = (words.next()?.parse().ok()?, words.next()?.parse().ok()?);
    words.next().is_none().then_some(pair)
}

/// The bytes free for this process on the filesystem of `path`.
fn free_bytes(path: &Path) -> Option<u64> {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut stat = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: `path` is a NUL-terminated string that lives through the
    // call, and `stat` is a buffer of the type's size that the call fills
    // when it returns 0; it is read only then.
    let filled = unsafe { libc::statvfs(path.as_ptr(), stat.as_mut_ptr()) } == 0;
    if !filled {
        return None;
    }
    // SAFETY: the call returned 0, so it wrote the whole structure.
    let stat = unsafe { stat.assume_init() };
    // Both are 64 bits wide on the targets the OS is built for.
    Some(stat.f_bavail.saturating_mul(stat.f_frsize))
}

#[cfg(test)]
mod tests {
    use super::*;
    use embra_swarm::proto::{DeclinedInvitation, Endpoint, Member};

    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("embra-swarmd-store-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    fn sealed_of(epoch: u8, machines: usize) -> SealedCharter {
        let members = (0..machines).map(|n| Member { instance: format!("m{n}"), ..Member::default() }).collect();
        let charter = Charter { epoch_id: vec![epoch; 16], name: "atlas".into(), members, ..Charter::default() };
        SealedCharter { charter: charter.encode_to_vec(), acceptances: Vec::new(), set: None }
    }

    fn entry(n: u8, size: usize) -> Envelope {
        Envelope { body: vec![n; size], signature: vec![n; 64] }
    }

    /// A directory that is new is given its layout's word and holds
    /// nothing. What is written is what a later start reads: the charter,
    /// each member's log in its order, what the brain acknowledged, where
    /// the members were reached.
    #[test]
    fn what_is_stored_is_what_a_later_start_reads() {
        let root = scratch("reads");
        let (mut store, stored) = Store::open(&root).unwrap();
        assert!(stored.sealed.is_none() && stored.pending.is_none() && stored.logs.is_empty());
        assert_eq!(fs::read_to_string(root.join("format")).unwrap(), "swarm.v1\n");
        assert_eq!(fs::metadata(&root).unwrap().permissions().mode() & 0o777, 0o700);

        let sealed = sealed_of(0xab, 3);
        store.seal(&sealed).unwrap();
        for n in 1..=3u8 {
            store.append(0, u64::from(n), &entry(n, 100 * usize::from(n))).unwrap();
        }
        store.append(2, 1, &entry(9, 70_000)).unwrap();
        store.acked(EntryRef { author: 0, seq: 2 }).unwrap();
        store.acked(EntryRef { author: 2, seq: 1 }).unwrap();
        let reach = vec![PeerEndpoints { member: 1, endpoints: vec![Endpoint { ip: vec![192, 0, 2, 111], scope: 0, port: 3347 }] }];
        store.reach(&reach).unwrap();
        store.settled(1, 7).unwrap();
        store.settled(2, 3).unwrap();
        let end = LedgerStatement { epoch_id: vec![0xab; 16], declare: Some(entry(4, 40)), key: Some(entry(1, 100)) };
        store.end(&end).unwrap();
        assert!(store.append(3, 1, &entry(1, 10)).is_err(), "a machine the charter does not name has no log");
        drop(store);

        let (_, stored) = Store::open(&root).unwrap();
        assert_eq!(stored.sealed, Some(sealed));
        assert_eq!(stored.logs.len(), 3);
        assert_eq!(stored.logs[0], [entry(1, 100), entry(2, 200), entry(3, 300)]);
        assert!(stored.logs[1].is_empty());
        assert_eq!(stored.logs[2], [entry(9, 70_000)]);
        assert_eq!(stored.acked, [EntryRef { author: 0, seq: 2 }, EntryRef { author: 2, seq: 1 }]);
        assert_eq!(stored.reach, reach);
        assert_eq!(stored.settled, Some((2, 3)), "the term, then how far its leader's log is settled: the last word");
        assert_eq!(stored.end, Some(end), "the end it took from a sealed ledger");
        let epoch = root.join("ab".repeat(16));
        fs::write(epoch.join("end"), [0xff, 0xff, 0xff]).unwrap();
        assert_eq!(Store::open(&root).unwrap().1.end, None, "one that does not read says nothing");
        for file in ["charter", "inbox", "peers", "settled", "end", "log/0.log"] {
            assert_eq!(fs::metadata(epoch.join(file)).unwrap().permissions().mode() & 0o777, 0o600, "{file}");
        }
        let _ = fs::remove_dir_all(&root);
    }

    /// An epoch taken back after the directory was lost is named by
    /// `taking-back` with the member that handed it, and is not `current`
    /// until its log is whole: an older release that starts in between
    /// sees no epoch. A directory of the epoch that is here already is
    /// never written over.
    #[test]
    fn an_epoch_that_is_taken_back_is_this_machines_once_its_log_is_whole() {
        let root = scratch("taking-back");
        let (mut store, _) = Store::open(&root).unwrap();
        let sealed = sealed_of(0xbe, 3);
        store.seal_again(&sealed, 1).unwrap();
        store.append(2, 1, &entry(4, 80)).unwrap();
        drop(store);
        assert!(!root.join("current").exists(), "not this machine's epoch yet");
        assert_eq!(fs::read_to_string(root.join("taking-back")).unwrap(), format!("{} 1\n", "be".repeat(16)));
        let (mut store, stored) = Store::open(&root).unwrap();
        assert_eq!((stored.sealed.as_ref(), stored.taking_back), (Some(&sealed), Some(1)), "a later start reads its log back still");
        assert_eq!(stored.logs[2], [entry(4, 80)]);
        assert!(stored.put_away.is_empty());
        store.whole().unwrap();
        drop(store);
        assert_eq!(fs::read_to_string(root.join("current")).unwrap(), format!("{}\n", "be".repeat(16)));
        assert!(!root.join("taking-back").exists());
        // A machine that stopped between the two files: `current` stands.
        fs::write(root.join("taking-back"), format!("{} 1\n", "be".repeat(16))).unwrap();
        let (mut store, stored) = Store::open(&root).unwrap();
        assert_eq!((stored.sealed.as_ref(), stored.taking_back), (Some(&sealed), None), "the machine's own epoch");
        assert!(store.seal_again(&sealed, 2).is_err(), "its directory is here: it is not written over");
        assert_eq!(fs::read_to_string(root.join("current")).unwrap(), format!("{}\n", "be".repeat(16)));
        let _ = fs::remove_dir_all(&root);
    }

    /// DATA can fill between the files with which an epoch is taken back.
    /// The next try writes them, and a start in between finds an epoch that
    /// is not here yet, and none that was put away. The charter was written
    /// first: the next try took the directory for one that was here before,
    /// and every later start did as well.
    #[test]
    fn taking_an_epoch_back_is_tried_again_where_it_failed_on_the_way() {
        let root = scratch("taking-back-again");
        let (mut store, _) = Store::open(&root).unwrap();
        let sealed = sealed_of(0xbe, 3);
        // In the place of the file that names it stands what no file replaces.
        fs::create_dir_all(root.join("taking-back").join("in-the-way")).unwrap();
        assert!(matches!(store.seal_again(&sealed, 1), Err(StoreError::Io(_))));
        fs::remove_dir_all(root.join("taking-back")).unwrap();
        drop(store);
        let (mut store, stored) = Store::open(&root).unwrap();
        assert!(stored.sealed.is_none() && stored.put_away.is_empty(), "nothing of it is here yet");
        store.seal_again(&sealed, 1).unwrap();
        store.append(2, 1, &entry(4, 80)).unwrap();
        drop(store);
        // The machine stopped before the charter was written.
        let charter = root.join("be".repeat(16)).join("charter");
        let held = fs::read(&charter).unwrap();
        fs::remove_file(&charter).unwrap();
        let (_, stored) = Store::open(&root).expect("the service starts");
        assert!(stored.sealed.is_none() && stored.taking_back.is_none() && stored.put_away.is_empty());
        fs::write(&charter, held).unwrap();
        assert_eq!(Store::open(&root).unwrap().1.taking_back, Some(1));
        let _ = fs::remove_dir_all(&root);
    }

    /// An epoch begins once in its directory. One that was here before (it
    /// was put away) is never written over by a charter that names its id
    /// again: the charter was replaced, the new epoch's entries went behind
    /// the old ones in the same files, what the brain had acknowledged of
    /// the old epoch was read as the new one's, and at a later start every
    /// log read as empty (the second look at the swarm, 2026-12-17). The
    /// same sealed charter again is no second beginning.
    #[test]
    fn an_epoch_does_not_begin_in_the_directory_of_one_that_was_here_before() {
        let root = scratch("begins-once");
        let (mut store, _) = Store::open(&root).unwrap();
        let first = sealed_of(0x44, 2);
        store.seal(&first).unwrap();
        store.seal(&first).expect("the same sealed charter again");
        store.append(0, 1, &entry(1, 100)).unwrap();
        store.acked(EntryRef { author: 0, seq: 1 }).unwrap();
        store.close().unwrap();

        // Another charter under the same id, as a machine that formed the first can write one.
        let mut again = Charter::decode(first.charter.as_slice()).unwrap();
        again.name = "another".into();
        let again = SealedCharter { charter: again.encode_to_vec(), acceptances: Vec::new(), set: None };
        let refused = store.seal(&again).expect_err("an epoch that was here before");
        assert!(refused.to_string().contains("was here before"), "{refused}");
        assert!(!root.join("current").exists(), "no epoch is begun");
        let dir = root.join("44".repeat(16));
        assert_eq!(fs::read(dir.join("charter")).unwrap(), first.encode_to_vec(), "its charter is as it was");
        drop(store);
        let (_, stored) = Store::open(&root).unwrap();
        assert_eq!((stored.sealed, stored.put_away), (None, vec![vec![0x44; 16]]), "and it is put away, as before");
        let _ = fs::remove_dir_all(&root);
    }

    /// The inbox is whole records. A last one that was cut off (the machine
    /// stopped, or DATA was full as it was written) is no record: it is cut
    /// away before the next one is written, as a log's is. It was left
    /// there, and every record after it was read at the wrong place: what
    /// the brain took from then on was handed to it again at each later
    /// start (the second look at the swarm, 2026-12-17).
    #[test]
    fn an_acknowledgement_that_was_cut_off_is_cut_away_before_the_next_is_written() {
        let root = scratch("inbox-cut");
        let (mut store, _) = Store::open(&root).unwrap();
        store.seal(&sealed_of(0x77, 2)).unwrap();
        store.acked(EntryRef { author: 1, seq: 1 }).unwrap();
        drop(store);
        let inbox = root.join("77".repeat(16)).join("inbox");
        let cut_off = |inbox: &std::path::Path| {
            let mut bytes = fs::read(inbox).unwrap();
            bytes.extend_from_slice(&[1, 0, 0, 0, 2]); // the first five bytes of a record
            fs::write(inbox, &bytes).unwrap();
        };
        // Cut off as the machine stopped: the next start reads the whole records.
        cut_off(&inbox);
        let (mut store, stored) = Store::open(&root).unwrap();
        assert_eq!(stored.acked, [EntryRef { author: 1, seq: 1 }]);
        store.acked(EntryRef { author: 1, seq: 2 }).unwrap();
        assert_eq!(fs::metadata(&inbox).unwrap().len(), 24, "two records, and nothing of the one that was cut off");
        // Cut off while the service runs (a write that failed midway).
        cut_off(&inbox);
        store.acked(EntryRef { author: 0, seq: 7 }).unwrap();
        drop(store);
        let (_, stored) = Store::open(&root).unwrap();
        assert_eq!(stored.acked, [EntryRef { author: 1, seq: 1 }, EntryRef { author: 1, seq: 2 }, EntryRef { author: 0, seq: 7 }]);
        let _ = fs::remove_dir_all(&root);
    }

    /// The epochs put away here are read from their directories at every
    /// start, and an epoch put away while it was read back is one of them.
    #[test]
    fn the_epochs_that_were_put_away_are_read_from_their_directories() {
        let root = scratch("put-away");
        let (mut store, _) = Store::open(&root).unwrap();
        store.seal(&sealed_of(0x11, 2)).unwrap();
        store.close().unwrap();
        store.seal_again(&sealed_of(0x22, 2), 0).unwrap();
        store.close().unwrap();
        assert!(!root.join("taking-back").exists(), "put away while it was read back");
        store.seal(&sealed_of(0x33, 2)).unwrap();
        fs::create_dir(root.join("not-an-epoch")).unwrap();
        fs::create_dir(root.join("é".repeat(16))).unwrap();
        drop(store);
        let (_, stored) = Store::open(&root).unwrap();
        assert_eq!(stored.put_away, [vec![0x11; 16], vec![0x22; 16]]);
        assert_eq!(stored.sealed, Some(sealed_of(0x33, 2)));
        let _ = fs::remove_dir_all(&root);
    }

    use std::os::unix::fs::PermissionsExt;

    /// What is settled is kept as two numbers. A store that holds none (an
    /// epoch from before the file, or one in which nothing is settled yet)
    /// and a file that does not read both say nothing, and the epoch is
    /// taken up all the same.
    #[test]
    fn a_settled_file_that_does_not_read_says_nothing() {
        let root = scratch("settled");
        let (mut store, _) = Store::open(&root).unwrap();
        store.seal(&sealed_of(0xcd, 2)).unwrap();
        drop(store);
        let (_, stored) = Store::open(&root).unwrap();
        assert!(stored.sealed.is_some() && stored.settled.is_none(), "no file");
        let file = root.join("cd".repeat(16)).join("settled");
        for (text, read) in [("1 9\n", Some((1, 9))), ("3 12", Some((3, 12))), ("", None), ("7\n", None), ("1 9 4\n", None), ("one nine\n", None), ("1 -9\n", None)] {
            fs::write(&file, text).unwrap();
            let (_, stored) = Store::open(&root).unwrap();
            assert_eq!(stored.settled, read, "{text:?}");
            assert!(stored.sealed.is_some(), "{text:?}: the epoch is taken up");
        }
        let _ = fs::remove_dir_all(&root);
    }

    /// A machine that stopped while a record was being written holds a
    /// last record that is cut off: it is dropped at the next start, the
    /// records before it stay, and the log goes on after them.
    #[test]
    fn a_last_record_that_was_cut_off_is_dropped_at_the_start() {
        let root = scratch("cut");
        let (mut store, _) = Store::open(&root).unwrap();
        store.seal(&sealed_of(1, 2)).unwrap();
        store.append(1, 1, &entry(1, 50)).unwrap();
        store.append(1, 2, &entry(2, 60)).unwrap();
        drop(store);
        let log = root.join("01".repeat(16)).join("log/1.log");
        let whole = fs::metadata(&log).unwrap().len();
        for cut in [1u64, 3, 4, 40] {
            let mut file = OpenOptions::new().append(true).open(&log).unwrap();
            let mut record = (200u32).to_le_bytes().to_vec();
            record.extend(vec![7u8; 200]);
            file.write_all(&record[..cut as usize]).unwrap();
            drop(file);
            let (mut store, stored) = Store::open(&root).unwrap();
            assert_eq!(stored.logs[1], [entry(1, 50), entry(2, 60)], "{cut} bytes of a third record");
            assert_eq!(fs::metadata(&log).unwrap().len(), whole);
            // The log goes on where its last whole record ends.
            if cut == 40 {
                store.append(1, 3, &entry(3, 70)).unwrap();
                drop(store);
                assert_eq!(Store::open(&root).unwrap().1.logs[1].len(), 3);
            }
        }
        let _ = fs::remove_dir_all(&root);
    }

    /// An entry's number is its place in its author's log, and the store
    /// writes it there or not at all: an entry past the next one is refused
    /// and leaves the file as it was. Written behind the last record
    /// whatever its number, an entry after one that could not be written
    /// took the missing one's place: the service said it held both, and
    /// every later start read the log only as far as the hole.
    #[test]
    fn an_entry_is_written_at_its_place_and_one_past_the_next_is_refused() {
        let root = scratch("place");
        let (mut store, _) = Store::open(&root).unwrap();
        store.seal(&sealed_of(7, 2)).unwrap();
        store.append(0, 1, &entry(1, 40)).unwrap();
        store.append(0, 2, &entry(2, 50)).unwrap();
        let log = root.join("07".repeat(16)).join("log/0.log");
        let two = fs::metadata(&log).unwrap().len();
        let refused = store.append(0, 4, &entry(4, 60)).expect_err("the third is missing");
        assert_eq!(refused.to_string(), "the swarm's directory: entry 4 of machine 0 is not the next of its log here, which holds 2: it is not written");
        assert_eq!(fs::metadata(&log).unwrap().len(), two, "nothing of it is in the file");
        assert!(store.append(0, 0, &entry(9, 10)).is_err(), "an entry's number starts at 1");
        store.append(0, 3, &entry(3, 60)).unwrap();
        store.append(0, 4, &entry(4, 60)).unwrap();
        drop(store);
        assert_eq!(Store::open(&root).unwrap().1.logs[0], [entry(1, 40), entry(2, 50), entry(3, 60), entry(4, 60)]);
        let _ = fs::remove_dir_all(&root);
    }

    /// What lies in a log past the place an entry is written at was never
    /// this start's: records a start read and did not take (an entry that
    /// did not verify, with every record behind it), or the rest of a write
    /// that failed. It is cut when that place is written. Left there, the
    /// true entry went behind it and no later start read it.
    #[test]
    fn what_lies_past_the_place_an_entry_is_written_at_is_cut() {
        let root = scratch("stale");
        let (mut store, _) = Store::open(&root).unwrap();
        store.seal(&sealed_of(8, 2)).unwrap();
        for n in 1..=3u8 {
            store.append(1, u64::from(n), &entry(n, 30)).unwrap();
        }
        drop(store);
        // A start that took the first record alone writes the second.
        let (mut store, stored) = Store::open(&root).unwrap();
        assert_eq!(stored.logs[1].len(), 3);
        store.append(1, 2, &entry(22, 45)).unwrap();
        drop(store);
        assert_eq!(Store::open(&root).unwrap().1.logs[1], [entry(1, 30), entry(22, 45)]);

        // The rest of a write that failed, behind the last whole record.
        let (mut store, _) = Store::open(&root).unwrap();
        let log = root.join("08".repeat(16)).join("log/1.log");
        let mut file = OpenOptions::new().append(true).open(&log).unwrap();
        file.write_all(&[(90u32).to_le_bytes().as_slice(), &[5u8; 20]].concat()).unwrap();
        drop(file);
        store.append(1, 3, &entry(33, 20)).unwrap();
        drop(store);
        assert_eq!(Store::open(&root).unwrap().1.logs[1], [entry(1, 30), entry(22, 45), entry(33, 20)]);
        let _ = fs::remove_dir_all(&root);
    }

    /// A directory of a layout this build does not know is left as it is:
    /// nothing in it is read, written or removed.
    #[test]
    fn a_directory_of_another_layout_is_left_alone() {
        let root = scratch("format");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("format"), "swarm.v9\n").unwrap();
        fs::write(root.join("current"), "something a later build wrote\n").unwrap();
        let refused = Store::open(&root).err().expect("another layout");
        assert_eq!(refused.to_string(), "the swarm's directory is of the layout \"swarm.v9\"; this build writes \"swarm.v1\" and leaves it alone");
        assert_eq!(fs::read_to_string(root.join("format")).unwrap(), "swarm.v9\n");
        assert_eq!(fs::read_to_string(root.join("current")).unwrap(), "something a later build wrote\n");
        let _ = fs::remove_dir_all(&root);
    }

    /// A power cut in the writes an epoch begins with. Once its sealed
    /// charter is on the disk it has begun, whichever of the writes behind it
    /// are missing; what was kept of its forming is given up last, and by the
    /// next start where it was not. An epoch that was put away is not begun
    /// again by it.
    #[test]
    fn an_epoch_that_began_is_this_machines_wherever_the_power_went() {
        let root = scratch("power");
        let sealed = sealed_of(4, 2);
        let declined = vec![DeclinedInvitation { machine: vec![7; 32], invite_id: vec![8; 16], answer: None, why: "its operator declined".to_string() }];
        let forming = Pending { leads: true, charter: sealed.charter.clone(), declined: declined.clone(), ..Pending::default() };
        let after = Some(Pending { declined, ..Pending::default() });
        for cut in ["before the charter", "behind the charter", "behind `current`"] {
            let _ = fs::remove_dir_all(&root);
            let (mut store, _) = Store::open(&root).unwrap();
            store.keep(Some(&forming)).unwrap();
            match cut {
                "before the charter" => fs::create_dir_all(root.join("04".repeat(16)).join("log")).unwrap(),
                "behind the charter" => {
                    store.seal(&sealed).unwrap();
                    fs::remove_file(root.join("current")).unwrap();
                }
                _ => store.seal(&sealed).unwrap(),
            }
            drop(store);
            let (mut store, stored) = Store::open(&root).unwrap();
            if cut == "before the charter" {
                assert!(stored.sealed.is_none() && stored.pending == Some(forming.clone()), "it is being formed still");
                continue;
            }
            assert_eq!((stored.sealed, stored.pending), (Some(sealed.clone()), after.clone()), "{cut}");
            store.append(0, 1, &entry(1, 10)).unwrap();
            // Put away, with the word on its forming back on the disk: the epoch is over.
            write_whole(&root.join("pending"), &forming.encode_to_vec()).unwrap();
            store.close().unwrap();
            let (_, stored) = Store::open(&root).unwrap();
            assert_eq!((stored.sealed, stored.pending), (None, after.clone()), "{cut}");
        }

        // `current` names another epoch still, one that is held apart: the one that began is this machine's all the same.
        let apart = sealed_of(5, 2);
        let begun = |under: &SealedCharter| {
            let _ = fs::remove_dir_all(&root);
            let (mut store, _) = Store::open(&root).unwrap();
            store.keep(Some(&forming)).unwrap();
            store.seal(under).unwrap();
            store.seal(&apart).unwrap();
        };
        begun(&sealed);
        let (_, stored) = Store::open(&root).unwrap();
        assert_eq!((stored.sealed, stored.pending), (Some(sealed.clone()), after.clone()));
        assert_eq!(fs::read_to_string(root.join("current")).unwrap(), format!("{}\n", "04".repeat(16)));
        // Not where the charter on the disk is another one under its id.
        let another = SealedCharter { charter: Charter { goal: "Another one.".to_string(), ..Charter::decode(sealed.charter.as_slice()).unwrap() }.encode_to_vec(), ..sealed.clone() };
        begun(&another);
        let (_, stored) = Store::open(&root).unwrap();
        assert_eq!((stored.sealed, stored.pending), (Some(apart.clone()), Some(forming.clone())));

        // A start does not end on the one write it can do without.
        begun(&sealed);
        let in_the_way = root.join(format!(".pending.tmp-{}", std::process::id()));
        fs::create_dir(&in_the_way).unwrap();
        for _ in 0..2 {
            let (_, stored) = Store::open(&root).unwrap();
            assert_eq!((stored.sealed, stored.pending), (Some(sealed.clone()), after.clone()));
        }
        fs::remove_dir(&in_the_way).unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    /// What is kept of an epoch that is being formed is there at the next
    /// start and gone once the epoch was dropped, or began: the declines
    /// that are kept with it stay. An epoch that
    /// was put away is no longer this machine's, and its directory stays.
    #[test]
    fn what_is_being_formed_is_kept_until_it_began_and_an_epoch_until_it_is_put_away() {
        let root = scratch("pending");
        let (mut store, _) = Store::open(&root).unwrap();
        let pending = Pending { leads: true, charter: vec![1, 2, 3], member: 0, ..Pending::default() };
        store.keep(Some(&pending)).unwrap();
        drop(store);
        let (mut store, stored) = Store::open(&root).unwrap();
        assert_eq!(stored.pending, Some(pending.clone()));
        store.keep(None).unwrap();
        store.keep(None).unwrap();
        assert!(Store::open(&root).unwrap().1.pending.is_none());

        // As an epoch begins the lobby says what stays: the declines.
        let declined = Pending { declined: vec![DeclinedInvitation { machine: vec![7; 32], invite_id: vec![8; 16], answer: None, why: "its operator declined".to_string() }], ..Pending::default() };
        store.keep(Some(&declined)).unwrap();
        store.seal(&sealed_of(2, 2)).unwrap();
        store.append(0, 1, &entry(1, 10)).unwrap();
        let (mut again, stored) = Store::open(&root).unwrap();
        assert!(stored.pending.as_ref() == Some(&declined) && stored.sealed.is_some());
        again.close().unwrap();
        let (_, stored) = Store::open(&root).unwrap();
        assert!(stored.sealed.is_none() && stored.logs.is_empty() && stored.pending == Some(declined));
        assert!(root.join("02".repeat(16)).join("log/0.log").exists(), "the epoch's directory stays as the record");
        // Nothing is appended for no epoch.
        assert!(again.append(0, 2, &entry(2, 10)).is_err());
        assert!(again.has_room() || free_bytes(&root).is_some_and(|free| free < FREE_RESERVE));
        let _ = fs::remove_dir_all(&root);
    }
}
