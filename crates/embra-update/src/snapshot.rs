//! Snapshots of STATE and DATA: a tar.gz under the backups directory with a
//! record beside it, the restore that puts one back, the list, the delete,
//! and the rotation of the automatic ones. The roots are a value, so the
//! tests run all of it under a temporary tree.
//!
//! What a snapshot holds: STATE whole but a halt's reason, the next-boot
//! marker, the saved clock, the web console's access token and `lost+found`
//! (`STATE_EXCLUDED`); DATA's database directory whole; DATA's workspace but the Guardian's build tree (its built artifacts kept: boot
//! reconcile loads them by hash) and its cargo home. Links stay links;
//! special files are skipped and named. Entries are `state/…` and
//! `data/…`, so the archive unpacks under the one parent of both.

use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use embra_boot::Release;
use embra_boot::next_boot::{MARKER_NAME, Scheduled};
use flate2::Compression;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::cli::valid_name;
use crate::paths::*;

/// Where STATE and DATA are (`<parent>/state`, `<parent>/data`) and where
/// the backups go.
pub struct Roots {
    pub parent: PathBuf,
    pub backups: PathBuf,
}

impl Roots {
    pub fn os() -> Roots {
        Roots { parent: PathBuf::from(EMBRA_ROOT), backups: PathBuf::from(BACKUPS_DIR) }
    }

    pub fn state(&self) -> PathBuf {
        self.parent.join("state")
    }

    pub fn data(&self) -> PathBuf {
        self.parent.join("data")
    }
}

/// `backup.json` beside the archive.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct Record {
    pub format: String,
    pub name: String,
    /// UTC, `YYYY-MM-DD_HHMMSS`, the name's prefix; for an upload under a
    /// name without one, when it was taken in.
    pub timestamp: String,
    pub label: String,
    /// `manual`, `scheduled` or `pending-slot`; `uploaded` for an archive
    /// that came from outside (`import`).
    pub taken_by: String,
    /// The release that took the snapshot; none for an upload, whose archive
    /// does not say.
    pub release: Option<ReleaseRecord>,
    /// WardSONDB's engine marker, when the database directory had one.
    pub data_engine: Option<String>,
    pub files: u64,
    pub bytes_uncompressed: u64,
    pub bytes_archive: u64,
    pub sha256: String,
    pub excluded: Vec<String>,
    pub skipped: Vec<String>,
    pub created_by: String,
    /// The staging a trial boot's snapshot was taken for (grubenv's
    /// `staging`, `embra_boot::state::BootState::staging`); none for any
    /// other snapshot, and absent from the file then.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub staging: Option<String>,
    /// Its place among the snapshots taken here, one more than the last had:
    /// the rotation's order, which no clock moves. None for one from before
    /// they were counted, and for an upload.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub number: Option<u64>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct ReleaseRecord {
    pub version: String,
    pub build_id: String,
    pub arch: String,
    pub engine: String,
}

impl From<&Release> for ReleaseRecord {
    fn from(r: &Release) -> Self {
        ReleaseRecord { version: r.version.clone(), build_id: r.build_id.clone(), arch: r.arch.clone(), engine: r.engine.clone() }
    }
}

/// One entry of the listing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listed {
    pub name: String,
    /// The record and the archive are both there and the name is final.
    pub complete: bool,
    pub archive_bytes: u64,
    pub record: Option<Record>,
}

impl Listed {
    pub fn label(&self) -> Option<&str> {
        self.record.as_ref().map(|r| r.label.as_str())
    }

    fn number(&self) -> Option<u64> {
        self.record.as_ref().and_then(|r| r.number)
    }

    /// The archive came from outside (`import`): whatever its label says,
    /// it is not a snapshot this machine took.
    pub fn uploaded(&self) -> bool {
        self.record.as_ref().is_some_and(|r| r.taken_by == UPLOADED)
    }

    /// `NAME  STATE  SIZE  label  release  taken_by`, one line.
    pub fn line(&self) -> String {
        let state = if self.complete { "ok" } else { "incomplete" };
        let size = format!("{} MB", self.archive_bytes / (1024 * 1024));
        match &self.record {
            Some(r) => format!(
                "{}  {state}  {size}  {}  {}  {}",
                self.name,
                r.label,
                r.release.as_ref().map(|x| x.version.as_str()).unwrap_or("-"),
                r.taken_by
            ),
            None => format!("{}  {state}  {size}", self.name),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Kind {
    Dir,
    File(u64),
    Symlink,
}

#[derive(Debug, Clone)]
struct Entry {
    archive: PathBuf,
    source: PathBuf,
    kind: Kind,
}

/// What a snapshot would hold.
pub struct Plan {
    entries: Vec<Entry>,
    pub bytes: u64,
    pub files: u64,
    pub skipped: Vec<String>,
}

/// Whether a path relative to the workspace is left out of a snapshot.
fn workspace_excluded(rel: &Path) -> bool {
    let rel_str = rel.to_string_lossy();
    if rel_str == GUARDIAN_CARGO_HOME || rel_str.starts_with(&format!("{GUARDIAN_CARGO_HOME}/")) {
        return true;
    }
    if rel_str == GUARDIAN_TARGET || rel_str.starts_with(&format!("{GUARDIAN_TARGET}/")) {
        // The chain down to the artifacts directory, and the artifacts.
        if GUARDIAN_ARTIFACTS.starts_with(&*rel_str) {
            return false;
        }
        if let Some(file) = rel_str.strip_prefix(&format!("{GUARDIAN_ARTIFACTS}/")) {
            return !(file.ends_with(".wasm") && !file.contains('/'));
        }
        return true;
    }
    false
}

/// Whether a path relative to STATE is left out.
fn state_excluded(rel: &Path) -> bool {
    rel.components().count() == 1 && STATE_EXCLUDED.iter().any(|x| rel == Path::new(x))
}

/// What a snapshot of `root` holds. The room is asked for while the OS runs
/// as well, whose database makes and removes files: one that went between the
/// listing and the look at it is none.
fn walk(root: &Path, archive_prefix: &Path, excluded: &dyn Fn(&Path) -> bool, plan: &mut Plan) -> Result<()> {
    let gone = |e: &io::Error| e.kind() == io::ErrorKind::NotFound;
    let mut stack = vec![PathBuf::new()];
    while let Some(rel) = stack.pop() {
        let dir = root.join(&rel);
        let listing = match fs::read_dir(&dir) {
            Err(e) if gone(&e) && rel != Path::new("") => continue,
            listing => listing.with_context(|| format!("read {}", dir.display()))?,
        };
        let mut names: Vec<_> = listing.filter_map(|e| e.ok().map(|e| e.file_name())).collect();
        names.sort();
        for name in names {
            let rel_child = rel.join(&name);
            if excluded(&rel_child) {
                continue;
            }
            let source = root.join(&rel_child);
            let meta = match fs::symlink_metadata(&source) {
                Err(e) if gone(&e) => continue,
                meta => meta.with_context(|| format!("stat {}", source.display()))?,
            };
            let archive = archive_prefix.join(&rel_child);
            let ft = meta.file_type();
            if ft.is_symlink() {
                plan.entries.push(Entry { archive, source, kind: Kind::Symlink });
                plan.files += 1;
            } else if ft.is_dir() {
                plan.entries.push(Entry { archive, source, kind: Kind::Dir });
                stack.push(rel_child);
            } else if ft.is_file() {
                plan.bytes += meta.len();
                plan.files += 1;
                plan.entries.push(Entry { archive, source, kind: Kind::File(meta.len()) });
            } else {
                plan.skipped.push(format!("{} (special file)", archive.display()));
            }
        }
    }
    Ok(())
}

pub fn plan(roots: &Roots) -> Result<Plan> {
    let mut plan = Plan { entries: Vec::new(), bytes: 0, files: 0, skipped: Vec::new() };
    let state = roots.state();
    if !state.is_dir() {
        bail!("STATE is not a directory: {}", state.display());
    }
    plan.entries.push(Entry { archive: PathBuf::from("state"), source: state.clone(), kind: Kind::Dir });
    walk(&state, Path::new("state"), &state_excluded, &mut plan)?;
    let data = roots.data();
    plan.entries.push(Entry { archive: PathBuf::from("data"), source: data.clone(), kind: Kind::Dir });
    for sub in DATA_TAKEN {
        let dir = data.join(sub);
        if !dir.is_dir() {
            continue;
        }
        let prefix = Path::new("data").join(sub);
        plan.entries.push(Entry { archive: prefix.clone(), source: dir.clone(), kind: Kind::Dir });
        if sub == WORKSPACE_DIR {
            walk(&dir, &prefix, &workspace_excluded, &mut plan)?;
        } else {
            walk(&dir, &prefix, &|_| false, &mut plan)?;
        }
    }
    Ok(plan)
}

/// What a snapshot leaves out of DATA, by name and sorted: every entry at
/// its root but [`DATA_TAKEN`], whatever it is. Read when the record is
/// written, so the backups' own directory is among them on the first
/// snapshot as well.
fn data_left_out(data: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(data)
        .map(|entries| {
            entries
                .filter_map(|entry| entry.ok())
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .filter(|name| !DATA_TAKEN.contains(&name.as_str()))
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}

/// The free-space rule: what the snapshot needs plus the reserve.
pub fn enough_space(free: u64, needed: u64, reserve: u64) -> bool {
    free >= needed.saturating_add(reserve)
}

/// Bytes free for an unprivileged writer on the filesystem of `path`.
pub fn free_bytes(path: &Path) -> io::Result<u64> {
    space(path, false).map(|space| space.bytes)
}

fn statvfs(path: &Path) -> io::Result<libc::statvfs> {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path with a NUL byte"))?;
    // SAFETY: a zeroed statvfs struct the call fills; the path is NUL-terminated.
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(c.as_ptr(), &mut st) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(st)
}

/// Bytes of the regular files under `path` (links not followed); 0 when absent.
pub fn tree_bytes(path: &Path) -> u64 {
    let mut total = 0;
    let mut stack = vec![path.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(rd) = fs::read_dir(&dir) else { continue };
        for e in rd.flatten() {
            let Ok(meta) = e.metadata() else { continue };
            if meta.file_type().is_symlink() {
                continue;
            }
            if meta.is_dir() {
                stack.push(e.path());
            } else if meta.is_file() {
                total += meta.len();
            }
        }
    }
    total
}

/// A writer that hashes and counts what passes through it.
pub struct HashingWriter<W: Write> {
    inner: W,
    hasher: Sha256,
    bytes: u64,
}

impl<W: Write> HashingWriter<W> {
    pub fn new(inner: W) -> Self {
        HashingWriter { inner, hasher: Sha256::new(), bytes: 0 }
    }

    pub fn finish(self) -> (W, String, u64) {
        (self.inner, hex::encode(self.hasher.finalize()), self.bytes)
    }
}

impl<W: Write> Write for HashingWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.hasher.update(&buf[..n]);
        self.bytes += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

#[cfg(test)]
pub fn sha256_of(path: &Path) -> io::Result<String> {
    let mut f = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

/// `YYYY-MM-DD_HHMMSS` in UTC for seconds since the epoch.
pub fn utc_stamp(secs: u64) -> String {
    let days = secs / 86_400;
    let rem = secs % 86_400;
    let (h, m, s) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    // Howard Hinnant's civil-from-days.
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let mo = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if mo <= 2 { y + 1 } else { y };
    format!("{y:04}-{mo:02}-{d:02}_{h:02}{m:02}{s:02}")
}

pub(crate) fn now_secs() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

pub(crate) fn sync_dir(path: &Path) -> io::Result<()> {
    File::open(path)?.sync_all()
}

/// What `create` came to.
pub enum CreateOutcome {
    Created(Box<Record>),
    Refused(String),
}

/// Whether a snapshot of what is there has room on DATA.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Room {
    /// It has: what the snapshot needs, and what DATA has free.
    Fits { needed: u64, free: u64 },
    /// It has not: the refusal, with the ways out that this machine has.
    Short(String),
}

/// The free-space rule on what is there now, and nothing else: no archive
/// and no directory is written. It is what `create` asks first, and what
/// `snapshot --check` answers with, so that a session can say that a
/// snapshot will not fit before it schedules one for a boot that would
/// refuse it.
pub fn room(roots: &Roots) -> Result<Room> {
    let plan = plan(roots)?;
    let free = free_bytes(&roots.data()).with_context(|| format!("free space of {}", roots.data().display()))?;
    Ok(room_for(roots, plan.bytes, free))
}

/// [`room`], with what the snapshot needs and what DATA has free given.
pub fn room_for(roots: &Roots, needed: u64, free: u64) -> Room {
    if enough_space(free, needed, RESERVE_BYTES) {
        return Room::Fits { needed, free };
    }
    Room::Short(format!("refused: {}", short_of_room(roots, needed, free)))
}

/// That DATA lacks the room, by how much, and what makes it.
fn short_of_room(roots: &Roots, needed: u64, free: u64) -> String {
    const MB: u64 = 1024 * 1024;
    format!(
        "DATA has {} MB free; the snapshot needs {} MB plus a reserve of {} MB. {}",
        free / MB,
        needed / MB,
        RESERVE_BYTES / MB,
        ways_to_room(!list(roots).is_empty(), holds_a_file(&crate::models::models_dir(roots)))
    )
}

/// Why a release that is staged on this machine now would not come up; none
/// where it can. Its first boot takes a snapshot of STATE and DATA before any
/// service starts, and halts where DATA has no room for it, at each of its
/// tries, until GRUB starts the release before it again. `grows_by` is what
/// DATA gains at that same boot, before the snapshot (`grow-data`).
pub fn no_room_for_a_trial(roots: &Roots, grows_by: u64) -> Option<String> {
    trial_lacks(roots, needed_and_free(roots, grows_by))
}

/// [`no_room_for_a_trial`] of partitions that are looked at without their
/// journals, as the installer looks at a disk. A machine that was not shut
/// down shows files there that cannot be read, whatever its room: what
/// cannot be told is no reason.
pub fn known_to_lack_room(roots: &Roots, grows_by: u64) -> Option<String> {
    let looked = needed_and_free(roots, grows_by);
    if looked.is_err() { None } else { trial_lacks(roots, looked) }
}

/// What the snapshot of a trial's first boot needs, and what DATA has free
/// at it.
fn needed_and_free(roots: &Roots, grows_by: u64) -> Result<(u64, u64)> {
    Ok((plan(roots)?.bytes, free_bytes(&roots.data())?.saturating_add(grows_by)))
}

/// [`no_room_for_a_trial`], with what the snapshot needs and what DATA will
/// have free.
fn trial_lacks(roots: &Roots, looked: Result<(u64, u64)>) -> Option<String> {
    const FIRST: &str = "the first boot of a new release takes a snapshot of STATE and DATA before it starts anything";
    match looked {
        Ok((needed, free)) if enough_space(free, needed, RESERVE_BYTES) => None,
        Ok((needed, free)) => Some(format!("{FIRST}, and it would stop at that: {}", short_of_room(roots, needed, free))),
        Err(e) => Some(format!("{FIRST}, and whether DATA has the room for it could not be told: {e:#}")),
    }
}

/// What makes room on DATA, of what this machine has: a way that is named
/// is one that works here. A larger disk always does: DATA takes the rest
/// of its disk at a boot (`grow-data`).
fn ways_to_room(a_backup: bool, a_model: bool) -> String {
    const DISK: &str = "DATA takes the rest of its disk at the next boot";
    let inside = match (a_backup, a_model) {
        (true, true) => "Deleting a backup (/backup delete <name>) or removing a native model's files (/native remove <model>) makes room",
        (true, false) => "Deleting a backup (/backup delete <name>) makes room",
        (false, true) => "Removing a native model's files (/native remove <model>) makes room",
        (false, false) => return format!("Room comes with a larger disk: {DISK}"),
    };
    format!("{inside}, and so does a larger disk: {DISK}")
}

/// Whether a regular file is anywhere under `dir`.
fn holds_a_file(dir: &Path) -> bool {
    let mut stack = vec![dir.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(rd) = fs::read_dir(&dir) else { continue };
        for e in rd.flatten() {
            match e.file_type() {
                Ok(t) if t.is_file() => return true,
                Ok(t) if t.is_dir() => stack.push(e.path()),
                _ => {}
            }
        }
    }
    false
}

/// Take a snapshot: the plan, the free-space rule, the archive written into
/// `<name>.partial`, hashed as it is written and fsynced, the record, then
/// the rename to its final name. A crash leaves a `.partial` that `list`
/// reports and `delete` removes.
pub fn create(roots: &Roots, label: &str, taken_by: &str, release: Option<&Release>, staging: Option<&str>, out: &mut impl Write) -> Result<CreateOutcome> {
    match begun_restore(roots) {
        Ok(None) => {}
        Ok(Some(name)) => {
            return Ok(CreateOutcome::Refused(format!(
                "refused: the restore of \"{name}\" did not finish, so STATE and DATA are partly replaced; the next normal boot runs it again"
            )));
        }
        Err(e) => return Ok(CreateOutcome::Refused(format!("refused: {}", unread_marker(roots, &e)))),
    }
    let plan = plan(roots)?;
    let free = free_bytes(&roots.data()).with_context(|| format!("free space of {}", roots.data().display()))?;
    if let Room::Short(refusal) = room_for(roots, plan.bytes, free) {
        return Ok(CreateOutcome::Refused(refusal));
    }
    writeln!(out, "plan: {} files, {} MB, {} skipped", plan.files, plan.bytes / (1024 * 1024), plan.skipped.len())?;
    let timestamp = utc_stamp(now_secs());
    let name = format!("{timestamp}_{label}");
    let final_dir = roots.backups.join(&name);
    if final_dir.exists() {
        bail!("a backup named {name} exists already");
    }
    let partial = roots.backups.join(format!("{name}{PARTIAL_SUFFIX}"));
    if partial.exists() {
        fs::remove_dir_all(&partial)?;
    }
    fs::create_dir_all(&partial).with_context(|| format!("create {}", partial.display()))?;

    let archive_path = partial.join(ARCHIVE);
    let file = File::create(&archive_path).with_context(|| format!("create {}", archive_path.display()))?;
    let encoder = GzEncoder::new(HashingWriter::new(file), Compression::fast());
    let mut builder = tar::Builder::new(encoder);
    builder.follow_symlinks(false);
    for e in &plan.entries {
        match e.kind {
            Kind::Dir => builder.append_dir(&e.archive, &e.source),
            Kind::File(_) | Kind::Symlink => builder.append_path_with_name(&e.source, &e.archive),
        }
        .with_context(|| format!("archive {}", e.source.display()))?;
    }
    let encoder = builder.into_inner().context("finish the archive")?;
    let hashing = encoder.finish().context("finish the compression")?;
    let (file, sha256, bytes_archive) = hashing.finish();
    file.sync_all()?;
    drop(file);
    writeln!(out, "archive: {} MB written, sha256 {}", bytes_archive / (1024 * 1024), &sha256[..16])?;

    let data_engine = fs::read_to_string(roots.data().join(DATABASE_DIR).join(ENGINE_MARKER)).ok().map(|s| s.trim().to_string());
    let record = Record {
        format: FORMAT.to_string(),
        name: name.clone(),
        timestamp,
        label: label.to_string(),
        taken_by: taken_by.to_string(),
        release: release.map(ReleaseRecord::from),
        data_engine,
        files: plan.files,
        bytes_uncompressed: plan.bytes,
        bytes_archive,
        sha256,
        excluded: [
            format!("state/{{{}}}", STATE_EXCLUDED.join(",")),
            format!("data/{WORKSPACE_DIR}/{GUARDIAN_TARGET} (except {GUARDIAN_ARTIFACTS}/*.wasm)"),
            format!("data/{WORKSPACE_DIR}/{GUARDIAN_CARGO_HOME}"),
        ]
        .into_iter()
        .chain(data_left_out(&roots.data()).into_iter().map(|name| format!("data/{name}")))
        .collect(),
        skipped: plan.skipped.clone(),
        created_by: "embra-update".to_string(),
        staging: staging.map(str::to_string),
        number: Some(1 + list(roots).iter().filter_map(Listed::number).max().unwrap_or(0)),
    };
    let record_path = partial.join(RECORD);
    let mut rf = File::create(&record_path)?;
    rf.write_all(serde_json::to_string_pretty(&record)?.as_bytes())?;
    rf.write_all(b"\n")?;
    rf.sync_all()?;
    drop(rf);
    sync_dir(&partial)?;
    fs::rename(&partial, &final_dir).with_context(|| format!("rename to {}", final_dir.display()))?;
    sync_dir(&roots.backups)?;
    Ok(CreateOutcome::Created(Box::new(record)))
}

/// What `list` prints, a line an entry. With `names_only` it is the names of
/// the complete backups and nothing else, so that a reader may take every
/// line for a name: a machine with no backup prints nothing. Without it a
/// machine with no backup says so in a line of its own.
pub fn listing(entries: &[Listed], names_only: bool, backups: &Path) -> Vec<String> {
    if names_only {
        return entries.iter().filter(|e| e.complete).map(|e| e.name.clone()).collect();
    }
    if entries.is_empty() {
        return vec![format!("no backups under {}", backups.display())];
    }
    entries.iter().map(Listed::line).collect()
}

/// Every entry under the backups directory, newest first (the names start
/// with the UTC stamp).
pub fn list(roots: &Roots) -> Vec<Listed> {
    let Ok(rd) = fs::read_dir(&roots.backups) else { return Vec::new() };
    let mut out: Vec<Listed> = rd
        .flatten()
        .filter(|e| e.path().is_dir())
        .map(|e| {
            let name = e.file_name().to_string_lossy().to_string();
            let dir = e.path();
            let record = fs::read_to_string(dir.join(RECORD)).ok().and_then(|t| serde_json::from_str::<Record>(&t).ok());
            let archive_bytes = fs::metadata(dir.join(ARCHIVE)).map(|m| m.len()).unwrap_or(0);
            let complete = !name.ends_with(PARTIAL_SUFFIX) && record.is_some() && dir.join(ARCHIVE).is_file();
            Listed { name, complete, archive_bytes, record }
        })
        .collect();
    out.sort_by(|a, b| b.name.cmp(&a.name));
    out
}

/// Whether a complete snapshot with this label was taken here: what
/// `snapshot --once` asks before a release's first run. An uploaded archive
/// with the label is another machine's or another time's and does not count.
/// With a staging (a trial boot's) it is a snapshot taken for that staging:
/// a try GRUB repeats finds the one its first try took, and a later staging
/// of the same release, whose label is the same, takes its own.
pub fn taken_here(entries: &[Listed], label: &str, staging: Option<&str>) -> bool {
    entries.iter().any(|e| {
        e.complete
            && !e.uploaded()
            && e.label() == Some(label)
            && staging.is_none_or(|s| e.record.as_ref().and_then(|r| r.staging.as_deref()) == Some(s))
    })
}

/// What a rotation did.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Rotated {
    pub removed: Vec<String>,
    /// Those that could not be removed, each with why: they stand until the
    /// next rotation.
    pub left: Vec<String>,
}

/// Remove the automatic snapshots beyond the newest `KEEP_AUTOMATIC`; a
/// manual one is never removed, and neither is an uploaded one, whatever
/// its label. The newest is the one taken last, by the records' numbers;
/// those from before they had one are older, by their names.
pub fn rotate(roots: &Roots) -> Rotated {
    rotate_with(roots, &|dir| fs::remove_dir_all(dir))
}

fn rotate_with(roots: &Roots, remove: &dyn Fn(&Path) -> io::Result<()>) -> Rotated {
    let mut automatic: Vec<Listed> = list(roots)
        .into_iter()
        .filter(|e| e.complete && !e.uploaded() && e.label().is_some_and(|l| l.starts_with(AUTOMATIC_PREFIX)))
        .collect();
    automatic.sort_by(|a, b| (b.number(), &b.name).cmp(&(a.number(), &a.name)));
    let mut rotated = Rotated::default();
    for e in automatic.into_iter().skip(KEEP_AUTOMATIC) {
        match remove(&roots.backups.join(&e.name)) {
            Ok(()) => rotated.removed.push(e.name),
            Err(why) => rotated.left.push(format!("{} ({why})", e.name)),
        }
    }
    rotated
}

/// Entries and the room they take, as a filesystem counts both: whole
/// blocks and never lengths, and an entry of its table each.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Usage {
    pub bytes: u64,
    pub entries: u64,
}

impl Usage {
    fn add(&mut self, bytes: u64) {
        self.bytes = self.bytes.saturating_add(bytes);
        self.entries += 1;
    }
}

/// What a filesystem still takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Space {
    /// The size of its blocks: the least a file takes.
    pub block: u64,
    pub bytes: u64,
    /// How many entries more; none where the filesystem has no table of a
    /// fixed size.
    pub entries: Option<u64>,
}

/// What the filesystem of `path` still takes. `to_root` counts the blocks
/// that are kept for root as well.
pub fn space(path: &Path, to_root: bool) -> io::Result<Space> {
    let st = statvfs(path)?;
    let blocks = if to_root { u128::from(st.f_bfree) } else { u128::from(st.f_bavail) };
    // The field types differ by platform (u64 on 64-bit Linux, narrower
    // elsewhere); the product is computed wide and saturated.
    #[allow(clippy::useless_conversion)]
    let (block, files, free_files) = (u64::from(st.f_frsize).max(1), u64::from(st.f_files), u64::from(st.f_favail));
    let bytes = u64::try_from(blocks * u128::from(block)).unwrap_or(u64::MAX);
    Ok(Space { block, bytes, entries: (files > 0).then_some(free_files) })
}

/// What removing `path`, and all that is under it, frees: the blocks that
/// each entry has, whatever length it gives (a file with holes has fewer).
/// A file with several names is counted once.
fn freed(path: &Path, counted: &mut std::collections::HashSet<(u64, u64)>) -> Usage {
    use std::os::unix::fs::MetadataExt;
    let mut total = Usage::default();
    let mut stack = vec![path.to_path_buf()];
    while let Some(path) = stack.pop() {
        let Ok(meta) = fs::symlink_metadata(&path) else { continue };
        if meta.is_dir() {
            stack.extend(fs::read_dir(&path).into_iter().flatten().flatten().map(|e| e.path()));
        } else if meta.nlink() > 1 && !counted.insert((meta.dev(), meta.ino())) {
            continue;
        }
        total.add(meta.blocks().saturating_mul(512));
    }
    total
}

/// What an archive holds for STATE and for DATA.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Holds {
    state: Usage,
    data: Usage,
}

/// Read the archive's members to the end: what each of the two filesystems
/// has to take, by the size of its blocks, or why the archive cannot be put
/// back.
fn holds<R: Read>(archive: &mut tar::Archive<R>, state_block: u64, data_block: u64) -> std::result::Result<Holds, String> {
    let damaged = |e: io::Error| format!("it is damaged or cut short ({e})");
    let mut holds = Holds::default();
    for entry in archive.entries().map_err(damaged)? {
        let entry = entry.map_err(damaged)?;
        let path = entry.path().map_err(damaged)?;
        let kind = entry.header().entry_type();
        let link = kind.is_symlink().then(|| entry.link_name_bytes().unwrap_or_default());
        crate::import::can_be_made(&path, link.as_deref())?;
        let (usage, block) = match path.components().find(|c| *c != std::path::Component::CurDir) {
            Some(std::path::Component::Normal(top)) if top == "state" => (&mut holds.state, state_block),
            Some(std::path::Component::Normal(top)) if top == "data" => (&mut holds.data, data_block),
            None => continue,
            Some(_) => return Err(format!("its member \"{}\" is outside state/ and data/", path.display())),
        };
        // A directory has a block, and so has a link whose target does not
        // fit into its entry. A file with holes has what is stored of it.
        let bytes = match (&link, kind.is_dir()) {
            (_, true) => block,
            (Some(to), _) if to.len() < 60 => 0,
            (Some(_), _) => block,
            (None, _) if kind.is_gnu_sparse() => entry.header().entry_size().map_err(damaged)?,
            (None, _) => entry.size(),
        };
        usage.add(bytes.div_ceil(block).saturating_mul(block));
    }
    Ok(holds)
}

/// A reader that hashes what passes through it.
struct HashingReader<R: Read> {
    inner: R,
    hasher: Sha256,
}

impl<R: Read> Read for HashingReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.hasher.update(&buf[..n]);
        Ok(n)
    }
}

/// Read an archive whole, before anything is removed for it: its hash, and
/// what [`holds`] says of its members.
fn read_whole(archive: &Path, state_block: u64, data_block: u64) -> io::Result<(String, std::result::Result<Holds, String>)> {
    let mut tar = tar::Archive::new(GzDecoder::new(HashingReader { inner: File::open(archive)?, hasher: Sha256::new() }));
    let holds = holds(&mut tar, state_block, data_block);
    let mut rest = tar.into_inner().into_inner();
    io::copy(&mut rest, &mut io::sink())?;
    Ok((hex::encode(rest.hasher.finalize()), holds))
}

/// Why a filesystem has no room for its part of a backup, once what the
/// restore replaces is gone; none where it has.
fn no_room(name: &str, disk: &str, space: &Space, freed: &Usage, needs: &Usage, reserve: u64) -> Option<String> {
    const MB: u64 = 1024 * 1024;
    if !enough_space(space.bytes.saturating_add(freed.bytes), needs.bytes, reserve) {
        return Some(format!(
            "{disk} has {} MB free ({} MB freed by the restore); \"{name}\" takes {} MB of it plus a reserve of {} MB",
            space.bytes / MB,
            freed.bytes / MB,
            needs.bytes.div_ceil(MB),
            reserve / MB
        ));
    }
    let entries = space.entries?.saturating_add(freed.entries);
    (entries < needs.entries).then(|| format!("{disk} takes {entries} files and directories once the restore has emptied it; \"{name}\" holds {}", needs.entries))
}

/// The marker of this machine's next boot.
fn marker(roots: &Roots) -> PathBuf {
    roots.state().join(MARKER_NAME)
}

/// The backup whose restore began here and did not end: STATE and DATA are
/// partly replaced. A marker that is there and does not read is an error: it
/// may be that restore's.
pub fn begun_restore(roots: &Roots) -> io::Result<Option<String>> {
    Ok(match Scheduled::read_from(&marker(roots))? {
        Some(Scheduled::BegunRestore { name }) => Some(name),
        _ => None,
    })
}

/// What such a marker leaves open.
fn unread_marker(roots: &Roots, e: &io::Error) -> String {
    format!("the marker of the next boot ({}) could not be read ({e}): a restore may have begun on this machine and not finished, so STATE and DATA may be partly replaced", marker(roots).display())
}

/// The line about a restore that did not finish, for whoever is asked which
/// backup to restore; none on a machine without one.
pub fn unfinished_restore(roots: &Roots) -> Option<String> {
    match begun_restore(roots) {
        Ok(None) => None,
        Ok(Some(name)) => Some(format!("The restore of \"{name}\" did not finish: STATE and DATA are partly replaced. The next normal boot runs it again.")),
        Err(e) => {
            let what = unread_marker(roots, &e);
            Some(format!("{}{}. The next normal boot stops at it.", what[..1].to_uppercase(), &what[1..]))
        }
    }
}

/// Take the marker of a restore away: it has ended, or the operator starts
/// the machine with what is there.
pub fn end_restore(roots: &Roots) -> io::Result<()> {
    fs::remove_file(marker(roots))?;
    sync_dir(&roots.state())
}

pub enum RestoreOutcome {
    Restored,
    /// Nothing was changed.
    Refused(String),
}

/// What STATE and DATA have for a restore; a test passes its own.
pub struct Spaces<'a> {
    pub state: &'a dyn Fn(&Path) -> io::Result<Space>,
    pub data: &'a dyn Fn(&Path) -> io::Result<Space>,
}

/// Put a snapshot back: the record and the archive checked against each
/// other, the engine against the running release, the archive read to its
/// end, the room of either filesystem; then the marker that says the
/// restore has begun, STATE emptied (but [`STATE_KEPT_BY_RESTORE`]), the
/// database and workspace directories removed, the archive unpacked under
/// the parent and seen on the disk, and the marker taken away. Until then a
/// boot that finds the marker runs the restore again from its beginning,
/// which comes to the same.
pub fn restore(roots: &Roots, name: &str, release: Option<&Release>, out: &mut impl Write) -> Result<RestoreOutcome> {
    restore_with(roots, name, release, out, &Spaces { state: &|dir| space(dir, true), data: &|dir| space(dir, false) })
}

pub fn restore_with(roots: &Roots, name: &str, release: Option<&Release>, out: &mut impl Write, spaces: &Spaces<'_>) -> Result<RestoreOutcome> {
    if !valid_name(name) {
        return Ok(RestoreOutcome::Refused(format!("restore: not a backup name: {name:?}")));
    }
    let dir = roots.backups.join(name);
    let record: Record = match fs::read_to_string(dir.join(RECORD)) {
        Ok(t) => serde_json::from_str(&t).with_context(|| format!("parse {}", dir.join(RECORD).display()))?,
        Err(_) => return Ok(RestoreOutcome::Refused(format!("restore: \"{name}\" is incomplete or missing (no {RECORD}); nothing was changed"))),
    };
    let archive = dir.join(ARCHIVE);
    if !archive.is_file() {
        return Ok(RestoreOutcome::Refused(format!("restore: \"{name}\" has no {ARCHIVE}; nothing was changed")));
    }
    if record.format != FORMAT {
        return Ok(RestoreOutcome::Refused(format!("restore: \"{name}\" is a {} record, not {FORMAT}", record.format)));
    }
    let (state, data) = (roots.state(), roots.data());
    let on_state = (spaces.state)(&state).with_context(|| format!("free space of {}", state.display()))?;
    let on_data = (spaces.data)(&data).with_context(|| format!("free space of {}", data.display()))?;
    writeln!(out, "check: reading {}", archive.display())?;
    let (sha, holds) = read_whole(&archive, on_state.block, on_data.block).with_context(|| format!("read {}; nothing was changed", archive.display()))?;
    if sha != record.sha256 {
        return Ok(RestoreOutcome::Refused(format!("restore: the archive of \"{name}\" does not match its record (sha256 {} vs {}); nothing was changed", &sha[..16], &record.sha256[..16.min(record.sha256.len())])));
    }
    if let (Some(data_engine), Some(rel)) = (&record.data_engine, release)
        && data_engine != &rel.engine
    {
        return Ok(RestoreOutcome::Refused(format!(
            "restore: \"{name}\" holds a {data_engine} database and this release runs {}; a database of the other engine cannot be opened. An embraOS built with {data_engine} can restore it; nothing was changed",
            rel.engine
        )));
    }
    let holds = match holds {
        Ok(holds) => holds,
        Err(why) => return Ok(RestoreOutcome::Refused(format!("restore: the archive of \"{name}\" cannot be put back: {why}; nothing was changed"))),
    };
    let going: Vec<PathBuf> = fs::read_dir(&state)
        .with_context(|| format!("read {}", state.display()))?
        .flatten()
        .filter(|e| !STATE_KEPT_BY_RESTORE.iter().any(|kept| e.file_name() == *kept))
        .map(|e| e.path())
        .collect();
    let mut counted = std::collections::HashSet::new();
    let mut sum = |paths: &[PathBuf]| {
        paths.iter().map(|p| freed(p, &mut counted)).fold(Usage::default(), |a, b| Usage { bytes: a.bytes.saturating_add(b.bytes), entries: a.entries + b.entries })
    };
    let from_state = sum(&going);
    let from_data = sum(&DATA_TAKEN.map(|sub| data.join(sub)));
    let short = no_room(name, "STATE", &on_state, &from_state, &holds.state, STATE_RESERVE_BYTES)
        .or_else(|| no_room(name, "DATA", &on_data, &from_data, &holds.data, RESERVE_BYTES));
    if let Some(why) = short {
        return Ok(RestoreOutcome::Refused(format!("restore: {why}; nothing was changed")));
    }

    Scheduled::BegunRestore { name: name.to_string() }
        .write_to(&marker(roots))
        .with_context(|| format!("the restore of \"{name}\" could not be marked as begun; nothing was changed"))?;
    replace(roots, &going, &record, &archive, out)
        .and_then(|()| end_restore(roots).context("take its marker away"))
        .with_context(|| format!("the restore of \"{name}\" did not finish; STATE and DATA are partly replaced, and the next normal boot runs it again"))?;
    writeln!(out, "restore: done — \"{name}\" is in place")?;
    Ok(RestoreOutcome::Restored)
}

/// The part of a restore that changes STATE and DATA. `going` are the
/// entries of STATE that it replaces.
fn replace(roots: &Roots, going: &[PathBuf], record: &Record, archive: &Path, out: &mut impl Write) -> Result<()> {
    let (state, data) = (roots.state(), roots.data());
    // Held from here on, so that a write that did not reach the disk is
    // among what they say at the end.
    let disks = [&state, &data].map(|dir| File::open(dir).map(|held| (dir.display().to_string(), held)));
    writeln!(out, "restore: emptying STATE and the database and workspace directories")?;
    for p in going {
        if fs::symlink_metadata(p)?.is_dir() {
            fs::remove_dir_all(p)?;
        } else {
            fs::remove_file(p)?;
        }
    }
    for sub in DATA_TAKEN {
        let p = data.join(sub);
        if p.exists() {
            fs::remove_dir_all(&p).with_context(|| format!("remove {}", p.display()))?;
        }
    }
    writeln!(out, "restore: unpacking {} files ({} MB)", record.files, record.bytes_uncompressed / (1024 * 1024))?;
    let mut ar = tar::Archive::new(GzDecoder::new(File::open(archive)?));
    ar.set_preserve_permissions(true);
    ar.set_unpack_xattrs(false);
    ar.set_overwrite(true);
    ar.unpack(&roots.parent).with_context(|| format!("unpack {} under {}", archive.display(), roots.parent.display()))?;
    for disk in disks {
        let (dir, held) = disk?;
        sync_filesystem(&held).with_context(|| format!("write {dir} to its disk"))?;
    }
    Ok(())
}

/// All that was written to the filesystem of `held` is on its disk, or the
/// error of a write that did not get there since `held` was opened.
#[cfg(target_os = "linux")]
fn sync_filesystem(held: &File) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    // SAFETY: syncfs(2) takes one descriptor, which `held` keeps open.
    if unsafe { libc::syncfs(held.as_raw_fd()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn sync_filesystem(held: &File) -> io::Result<()> {
    held.sync_all()
}

/// Remove one backup by name; `false` when there is none.
pub fn delete(roots: &Roots, name: &str) -> Result<bool> {
    if !valid_name(name) && !name.strip_suffix(PARTIAL_SUFFIX).is_some_and(valid_name) {
        bail!("not a backup name: {name:?}");
    }
    let dir = roots.backups.join(name);
    if !dir.is_dir() {
        return Ok(false);
    }
    fs::remove_dir_all(&dir).with_context(|| format!("remove {}", dir.display()))?;
    Ok(true)
}

/// Every path of a tree with its content, for the tests' comparisons.
#[cfg(test)]
pub fn tree_files(root: &Path) -> std::collections::BTreeMap<String, String> {
    let mut out = std::collections::BTreeMap::new();
    let mut stack = vec![PathBuf::new()];
    while let Some(rel) = stack.pop() {
        let Ok(rd) = fs::read_dir(root.join(&rel)) else { continue };
        for e in rd.flatten() {
            let r = rel.join(e.file_name());
            let meta = fs::symlink_metadata(e.path()).unwrap();
            let key = r.to_string_lossy().to_string();
            if meta.file_type().is_symlink() {
                out.insert(key, format!("-> {}", fs::read_link(e.path()).unwrap().display()));
            } else if meta.is_dir() {
                out.insert(key, "dir".into());
                stack.push(r);
            } else {
                out.insert(key, fs::read_to_string(e.path()).unwrap_or_else(|_| "?".into()));
            }
        }
    }
    out
}

/// A temporary STATE and DATA and what a machine keeps in them, for this
/// module's tests and the import's.
#[cfg(test)]
pub mod test_support {
    use super::*;
    use std::os::unix::fs::symlink;

    pub fn temp_roots(tag: &str) -> Roots {
        let parent = std::env::temp_dir().join(format!("embra-update-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&parent);
        let roots = Roots { parent: parent.clone(), backups: parent.join("data").join("backups") };
        fs::create_dir_all(roots.state()).unwrap();
        fs::create_dir_all(roots.data()).unwrap();
        fs::create_dir_all(&roots.backups).unwrap();
        roots
    }

    pub fn populate(roots: &Roots) {
        let s = roots.state();
        fs::write(s.join("soul.sha256"), "abc").unwrap();
        fs::create_dir_all(s.join("pki")).unwrap();
        fs::write(s.join("pki/ca.key"), "KEY").unwrap();
        fs::create_dir_all(s.join("ca-certificates")).unwrap();
        fs::write(s.join("ca-certificates/op.pem"), "PEM").unwrap();
        fs::write(s.join("halt_reason"), "old halt").unwrap();
        fs::write(s.join("next-boot"), "mode=snapshot").unwrap();
        fs::write(s.join("last-known-time"), "time=1794500000\n").unwrap();
        fs::create_dir_all(s.join("lost+found")).unwrap();
        let d = roots.data();
        fs::create_dir_all(d.join("wardsondb/db")).unwrap();
        fs::write(d.join("wardsondb/.engine"), "fjall\n").unwrap();
        fs::write(d.join("wardsondb/db/seg1"), "SEG").unwrap();
        let w = d.join("workspace");
        fs::create_dir_all(w.join(".guardian/target/wasm32-unknown-unknown/release")).unwrap();
        fs::create_dir_all(w.join(".guardian/target/debug")).unwrap();
        fs::create_dir_all(w.join(".guardian/cargo-home")).unwrap();
        fs::create_dir_all(w.join(".ssh")).unwrap();
        fs::write(w.join("notes.txt"), "notes").unwrap();
        symlink("notes.txt", w.join("link")).unwrap();
        fs::write(w.join(".guardian/target/wasm32-unknown-unknown/release/tool.wasm"), "WASM").unwrap();
        fs::write(w.join(".guardian/target/wasm32-unknown-unknown/release/tool.d"), "deps").unwrap();
        fs::write(w.join(".guardian/target/debug/junk"), "JUNK").unwrap();
        fs::write(w.join(".guardian/cargo-home/reg"), "REG").unwrap();
        fs::write(w.join(".ssh/id_ed25519"), "SSHKEY").unwrap();
    }

    pub fn release(engine: &str) -> Release {
        Release::parse(&format!("VERSION=0.24.0-phase2\nBUILD_ID=abc\nARCH=x86_64\nENGINE={engine}\nBUILT=now\n")).unwrap()
    }

    /// One member of a hand-made archive.
    pub enum M<'a> {
        Dir(&'a str),
        File(&'a str, &'a [u8]),
        /// A file whose name stands in a record of its own, whatever its bytes.
        Named(&'a [u8], &'a [u8]),
        /// A link; one that leads nowhere with an empty target.
        Link(&'a str, &'a str),
        Hard(&'a str, &'a str),
        /// A file of this size, all holes but these bytes at its end.
        Sparse(&'a str, u64, &'a [u8]),
    }

    /// A number as a tar header holds it: eleven octal digits and a NUL.
    pub fn octal(n: u64) -> [u8; 12] {
        let mut field = [0u8; 12];
        field[..11].copy_from_slice(format!("{n:011o}").as_bytes());
        field
    }

    pub fn tar_of(members: &[M]) -> Vec<u8> {
        let mut b = tar::Builder::new(Vec::new());
        for m in members {
            let mut h = tar::Header::new_gnu();
            h.set_mode(0o644);
            match m {
                M::Dir(path) => {
                    h.set_entry_type(tar::EntryType::Directory);
                    h.set_mode(0o755);
                    h.set_size(0);
                    b.append_data(&mut h, path, io::empty()).unwrap();
                }
                M::File(path, body) => {
                    h.set_entry_type(tar::EntryType::Regular);
                    h.set_size(body.len() as u64);
                    b.append_data(&mut h, path, *body).unwrap();
                }
                M::Named(name, body) => {
                    let mut long = tar::Header::new_gnu();
                    long.set_entry_type(tar::EntryType::GNULongName);
                    long.as_gnu_mut().unwrap().name[..13].copy_from_slice(b"././@LongLink");
                    long.set_size(name.len() as u64 + 1);
                    long.set_cksum();
                    b.append(&long, name.chain(&[0u8][..])).unwrap();
                    h.set_entry_type(tar::EntryType::Regular);
                    h.set_size(body.len() as u64);
                    h.set_path("named-above").unwrap();
                    h.set_cksum();
                    b.append(&h, *body).unwrap();
                }
                M::Link(path, to) => {
                    h.set_entry_type(tar::EntryType::Symlink);
                    h.set_size(0);
                    if to.is_empty() {
                        b.append_data(&mut h, path, io::empty()).unwrap();
                    } else {
                        b.append_link(&mut h, path, to).unwrap();
                    }
                }
                M::Hard(path, to) => {
                    h.set_entry_type(tar::EntryType::Link);
                    h.set_size(0);
                    b.append_link(&mut h, path, to).unwrap();
                }
                M::Sparse(path, real_size, tail) => {
                    h.set_entry_type(tar::EntryType::GNUSparse);
                    h.set_size(tail.len() as u64);
                    h.set_path(path).unwrap();
                    let gnu = h.as_gnu_mut().unwrap();
                    gnu.sparse[0].offset = octal(real_size - tail.len() as u64);
                    gnu.sparse[0].numbytes = octal(tail.len() as u64);
                    gnu.realsize = octal(*real_size);
                    h.set_cksum();
                    b.append(&h, *tail).unwrap();
                }
            }
        }
        b.into_inner().unwrap()
    }

    pub fn gz(tar: &[u8]) -> Vec<u8> {
        let mut e = GzEncoder::new(Vec::new(), Compression::fast());
        e.write_all(tar).unwrap();
        e.finish().unwrap()
    }

    /// The least a backup holds, and more.
    pub fn with_trees<'a>(more: Vec<M<'a>>) -> Vec<M<'a>> {
        let mut all: Vec<M<'a>> = vec![M::Dir("state"), M::Dir("data"), M::Dir("data/wardsondb")];
        all.extend(more);
        all
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::*;
    use super::*;

    #[test]
    fn a_snapshot_round_trips_under_a_temporary_root_and_keeps_links_as_links() {
        let roots = temp_roots("roundtrip");
        populate(&roots);
        let mut out = Vec::new();
        let record = match create(&roots, "manual", "manual", Some(&release("fjall")), None, &mut out).unwrap() {
            CreateOutcome::Created(r) => *r,
            CreateOutcome::Refused(m) => panic!("refused: {m}"),
        };
        assert_eq!(record.format, FORMAT);
        assert_eq!(record.label, "manual");
        assert_eq!(record.data_engine.as_deref(), Some("fjall"));
        assert_eq!(record.release.as_ref().unwrap().version, "0.24.0-phase2");
        assert!(record.name.ends_with("_manual"));
        let listed = list(&roots);
        assert_eq!(listed.len(), 1);
        assert!(listed[0].complete);
        assert_eq!(listed[0].name, record.name);
        assert!(listed[0].line().starts_with(&record.name));
        assert_eq!(sha256_of(&roots.backups.join(&record.name).join(ARCHIVE)).unwrap(), record.sha256);

        // What the archive holds, read back by tar: links as links, the
        // Guardian build tree only as its artifacts, no halt reason, no
        // marker, nothing of the cargo home.
        let mut ar = tar::Archive::new(GzDecoder::new(File::open(roots.backups.join(&record.name).join(ARCHIVE)).unwrap()));
        let mut entries: Vec<(String, String)> = Vec::new();
        for e in ar.entries().unwrap() {
            let e = e.unwrap();
            let kind = if e.header().entry_type().is_symlink() {
                format!("-> {}", e.link_name().unwrap().unwrap().display())
            } else if e.header().entry_type().is_dir() {
                "dir".into()
            } else {
                "file".into()
            };
            entries.push((e.path().unwrap().to_string_lossy().to_string(), kind));
        }
        let names: Vec<&str> = entries.iter().map(|(n, _)| n.as_str()).collect();
        assert!(names.contains(&"state/soul.sha256"));
        assert!(names.contains(&"state/pki/ca.key"));
        assert!(names.contains(&"data/wardsondb/.engine"));
        assert!(names.contains(&"data/workspace/notes.txt"));
        assert!(names.contains(&"data/workspace/.guardian/target/wasm32-unknown-unknown/release/tool.wasm"));
        assert!(names.contains(&"data/workspace/.ssh/id_ed25519"));
        for absent in ["state/halt_reason", "state/next-boot", "state/last-known-time", "state/lost+found", "data/workspace/.guardian/target/debug/junk", "data/workspace/.guardian/target/wasm32-unknown-unknown/release/tool.d", "data/workspace/.guardian/cargo-home/reg", "data/backups"] {
            assert!(!names.contains(&absent), "{absent} must be left out");
        }
        assert!(entries.iter().any(|(n, k)| n == "data/workspace/link" && k == "-> notes.txt"));

        // Change the tree, then restore: the original is back, the excluded
        // files are gone (not restored), the link is a link.
        fs::write(roots.state().join("soul.sha256"), "tampered").unwrap();
        fs::remove_file(roots.data().join("workspace/notes.txt")).unwrap();
        fs::write(roots.state().join("stray"), "x").unwrap();
        // The machine has run on since the snapshot, and its clock was saved again.
        fs::write(roots.state().join("last-known-time"), "time=1794600000\n").unwrap();
        let mut out = Vec::new();
        assert!(matches!(restore(&roots, &record.name, Some(&release("fjall")), &mut out).unwrap(), RestoreOutcome::Restored));
        let files = tree_files(&roots.parent);
        assert_eq!(files.get("state/soul.sha256").map(String::as_str), Some("abc"));
        assert_eq!(files.get("data/workspace/notes.txt").map(String::as_str), Some("notes"));
        assert_eq!(files.get("data/workspace/link").map(String::as_str), Some("-> notes.txt"));
        assert_eq!(files.get("data/wardsondb/db/seg1").map(String::as_str), Some("SEG"));
        assert!(!files.contains_key("state/halt_reason"), "the halt reason is not restored");
        assert!(!files.contains_key("state/next-boot"));
        assert!(!files.contains_key("state/stray"), "STATE was emptied first");
        assert!(files.contains_key("state/lost+found"), "lost+found stays");
        assert_eq!(
            files.get("state/last-known-time").map(String::as_str),
            Some("time=1794600000\n"),
            "the saved clock is the machine's: no snapshot holds it and a restore leaves the latest one in place"
        );
        assert!(!files.contains_key("data/workspace/.guardian/target/debug/junk"));
        assert!(files.contains_key("data/workspace/.guardian/target/wasm32-unknown-unknown/release/tool.wasm"));
        assert!(files.contains_key(&format!("data/backups/{}", record.name)), "the backups survive a restore");
        fs::remove_dir_all(&roots.parent).unwrap();
    }

    #[test]
    fn the_free_space_rule_is_needed_plus_the_reserve() {
        assert!(enough_space(1000, 500, 400));
        assert!(enough_space(900, 500, 400));
        assert!(!enough_space(899, 500, 400));
        assert!(enough_space(u64::MAX, u64::MAX, 1), "no overflow");
        assert!(free_bytes(Path::new("/")).unwrap() > 0);
        assert!(free_bytes(Path::new("/nonexistent/dir")).is_err());
    }

    /// The room is the rule on what is there, and asking for it writes
    /// nothing: no archive and no directory, on a tree that fits and on one
    /// that does not.
    #[test]
    fn the_room_is_asked_without_a_byte_written() {
        let roots = temp_roots("room");
        populate(&roots);
        let before = tree_files(&roots.parent);
        let needed = plan(&roots).unwrap().bytes;
        assert!(matches!(room(&roots).unwrap(), Room::Fits { needed: n, .. } if n == needed), "this host's disk has room for a few bytes");
        assert_eq!(room_for(&roots, needed, needed + RESERVE_BYTES), Room::Fits { needed, free: needed + RESERVE_BYTES });
        assert!(matches!(room_for(&roots, needed, needed + RESERVE_BYTES - 1), Room::Short(_)), "one byte under the rule");
        assert_eq!(tree_files(&roots.parent), before, "nothing was written, by the question or by its refusal");
        assert!(list(&roots).is_empty());
        fs::remove_dir_all(&roots.parent).unwrap();
    }

    /// A release is staged only where the snapshot of its first boot has the
    /// room: the rule and the ways to room are the snapshot's own, what DATA
    /// gains at that boot counts, and a STATE or a DATA that cannot be read
    /// is no yes.
    #[test]
    fn a_release_is_staged_where_its_trials_snapshot_has_room() {
        let roots = temp_roots("trial-room");
        populate(&roots);
        let needed = plan(&roots).unwrap().bytes;
        assert_eq!(no_room_for_a_trial(&roots, 0), None, "this host's disk has room for a few bytes");
        assert_eq!(trial_lacks(&roots, Ok((needed, needed + RESERVE_BYTES))), None);
        let why = trial_lacks(&roots, Ok((needed, needed + RESERVE_BYTES - 1))).expect("one byte under the rule");
        let Room::Short(refusal) = room_for(&roots, needed, needed + RESERVE_BYTES - 1) else { panic!("the snapshot's own rule") };
        assert!(why.starts_with("the first boot of a new release takes a snapshot of STATE and DATA") && why.ends_with(refusal.strip_prefix("refused: ").unwrap()), "{why}");
        assert_eq!(no_room_for_a_trial(&roots, u64::MAX), None, "what the disk gains is counted, and nothing overflows");
        fs::remove_dir_all(roots.state()).unwrap();
        assert!(no_room_for_a_trial(&roots, 0).is_some_and(|why| why.contains("could not be told")));
        assert_eq!(known_to_lack_room(&roots, 0), None, "a look without the journal goes by what it could read");
        fs::remove_dir_all(&roots.parent).unwrap();
    }

    /// What `list` prints: with names alone, the complete backups' names
    /// and no other line, on a machine with none nothing at all (the brain
    /// counts the lines); without, a line an entry, or the line that says
    /// there are none.
    #[test]
    fn the_names_alone_are_names_alone_and_an_empty_list_says_so_only_in_full() {
        let roots = temp_roots("listing");
        populate(&roots);
        assert_eq!(listing(&list(&roots), true, &roots.backups), Vec::<String>::new(), "no backup: no line to count");
        assert_eq!(listing(&list(&roots), false, &roots.backups), [format!("no backups under {}", roots.backups.display())]);
        fake_entry(&roots, "2026-12-03_030222_manual", "manual", None, false);
        fake_entry(&roots, "2026-12-02_010101_half", "manual", None, false);
        fs::remove_file(roots.backups.join("2026-12-02_010101_half").join(RECORD)).unwrap();
        let entries = list(&roots);
        assert_eq!(listing(&entries, true, &roots.backups), ["2026-12-03_030222_manual"], "the incomplete one is no name to restore");
        let full = listing(&entries, false, &roots.backups);
        assert_eq!(full.len(), 2);
        assert!(full[0].starts_with("2026-12-03_030222_manual  ok  ") && full[1].starts_with("2026-12-02_010101_half  incomplete  "), "{full:?}");
        fs::remove_dir_all(&roots.parent).unwrap();
    }

    /// A refusal names the ways to room that this machine has, and no other:
    /// a backup to delete only where one is, a native model's files only
    /// where some are, and a larger disk always.
    #[test]
    fn a_refusal_names_the_ways_to_room_that_work_here() {
        const MB: u64 = 1024 * 1024;
        let roots = temp_roots("ways");
        populate(&roots);
        let short = |roots: &Roots| match room_for(roots, 290 * MB, 539 * MB) {
            Room::Short(refusal) => refusal,
            fits => panic!("{fits:?}"),
        };
        assert_eq!(
            short(&roots),
            "refused: DATA has 539 MB free; the snapshot needs 290 MB plus a reserve of 256 MB. Room comes with a larger disk: DATA takes the rest of its disk at the next boot"
        );
        fake_entry(&roots, "2026-12-03_030222_manual", "manual", None, false);
        let with_a_backup = short(&roots);
        assert!(with_a_backup.ends_with("Deleting a backup (/backup delete <name>) makes room, and so does a larger disk: DATA takes the rest of its disk at the next boot"), "{with_a_backup}");
        let model = crate::models::models_dir(&roots).join("qwen3.8-27b");
        fs::create_dir_all(&model).unwrap();
        assert!(!short(&roots).contains("/native remove"), "a model's empty directory holds nothing to remove");
        fs::write(model.join("model.gguf"), b"weights").unwrap();
        let with_both = short(&roots);
        assert!(with_both.contains("Deleting a backup (/backup delete <name>) or removing a native model's files (/native remove <model>) makes room, and so does a larger disk"), "{with_both}");
        fs::remove_dir_all(roots.backups.join("2026-12-03_030222_manual")).unwrap();
        let with_a_model = short(&roots);
        assert!(with_a_model.contains("Removing a native model's files (/native remove <model>) makes room") && !with_a_model.contains("/backup delete"), "{with_a_model}");
        fs::remove_dir_all(&roots.parent).unwrap();
    }

    fn fake_entry(roots: &Roots, name: &str, label: &str, engine: Option<&str>, partial: bool) {
        fake_entry_by(roots, name, label, "manual", engine, partial);
    }

    fn fake_entry_by(roots: &Roots, name: &str, label: &str, taken_by: &str, engine: Option<&str>, partial: bool) {
        let dir = roots.backups.join(if partial { format!("{name}{PARTIAL_SUFFIX}") } else { name.to_string() });
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(ARCHIVE), b"not a real archive").unwrap();
        let sha = sha256_of(&dir.join(ARCHIVE)).unwrap();
        let record = Record {
            format: FORMAT.into(),
            name: name.into(),
            timestamp: name.split('_').take(2).collect::<Vec<_>>().join("_"),
            label: label.into(),
            taken_by: taken_by.into(),
            release: None,
            data_engine: engine.map(str::to_string),
            files: 1,
            bytes_uncompressed: 10,
            bytes_archive: 18,
            sha256: sha,
            excluded: vec![],
            skipped: vec![],
            created_by: "test".into(),
            staging: None,
            number: None,
        };
        if !partial {
            fs::write(dir.join(RECORD), serde_json::to_string(&record).unwrap()).unwrap();
        }
    }

    /// An entry whose archive holds `members`, and a record that fits it.
    fn entry_with(roots: &Roots, name: &str, members: Vec<M>) {
        fake_entry(roots, name, "manual", None, false);
        let dir = roots.backups.join(name);
        fs::write(dir.join(ARCHIVE), gz(&tar_of(&members))).unwrap();
        let mut record: Record = serde_json::from_str(&fs::read_to_string(dir.join(RECORD)).unwrap()).unwrap();
        record.sha256 = sha256_of(&dir.join(ARCHIVE)).unwrap();
        fs::write(dir.join(RECORD), serde_json::to_string(&record).unwrap()).unwrap();
    }

    /// The restore of `name`, and what it said when it did not end.
    fn restored(roots: &Roots, name: &str) -> std::result::Result<(), String> {
        match restore(roots, name, None, &mut Vec::new()) {
            Ok(RestoreOutcome::Restored) => Ok(()),
            Ok(RestoreOutcome::Refused(why)) => Err(why),
            Err(e) => Err(format!("{e:#}")),
        }
    }

    /// A marker that is there and does not read may be that of a restore
    /// that has begun. No snapshot is taken of such a machine, the operator
    /// at the menu is told, and a restore puts its own marker in the place of
    /// the one that did not read and takes it away at its end.
    #[test]
    fn a_marker_that_does_not_read_is_not_taken_for_none() {
        let roots = temp_roots("unread-marker");
        populate(&roots);
        assert_eq!(unfinished_restore(&roots), None);
        // What stands there is no text: root reads it no better than another user.
        fs::write(marker(&roots), b"mode=restore\nname=\xff\xfe\nbegun=1\n").unwrap();
        assert!(begun_restore(&roots).is_err());
        let line = unfinished_restore(&roots).expect("it is said");
        assert!(line.starts_with("The marker of the next boot (") && line.contains("could not be read") && line.ends_with("may be partly replaced. The next normal boot stops at it."), "{line}");
        let CreateOutcome::Refused(why) = create(&roots, "manual", "test", None, None, &mut Vec::new()).unwrap() else { panic!("a snapshot was taken") };
        assert!(why.starts_with("refused: the marker of the next boot (") && why.contains("could not be read"), "{why}");
        assert!(list(&roots).is_empty(), "nothing was written");
        let name = "2026-11-05_101200_manual";
        entry_with(&roots, name, with_trees(vec![M::File("state/soul.sha256", b"theirs")]));
        assert_eq!(restored(&roots, name), Ok(()));
        assert!(!marker(&roots).exists() && unfinished_restore(&roots).is_none());
        fs::remove_dir_all(&roots.parent).unwrap();
    }

    /// A restore that ends on the way, as a power cut ends one, leaves the
    /// marker that has the next boot run it again: STATE and DATA are partly
    /// replaced then, and nothing else says so.
    #[test]
    fn a_restore_that_ended_on_the_way_is_marked_as_begun() {
        let roots = temp_roots("cut");
        populate(&roots);
        let name = "2026-11-05_101200_manual";
        // It reads to its end and cannot be unpacked to it: a file stands
        // where a later member needs a directory.
        entry_with(&roots, name, with_trees(vec![M::File("state/soul.sha256", b"theirs"), M::File("state/f", b"x"), M::File("state/f/g", b"y")]));
        let said = restored(&roots, name).expect_err("the archive cannot be unpacked");
        let files = tree_files(&roots.parent);
        assert_eq!(files.get("state/soul.sha256").map(String::as_str), Some("theirs"), "STATE is partly replaced");
        assert!(!files.contains_key("data/workspace/notes.txt"), "and DATA is emptied");
        assert_eq!(files.get("state/next-boot").map(String::as_str), Some("mode=restore\nname=2026-11-05_101200_manual\nbegun=1\n"));
        assert!(said.contains("did not finish") && said.contains("the next normal boot runs it again"), "{said}");
        assert_eq!(begun_restore(&roots).unwrap().as_deref(), Some(name));

        // No snapshot is taken of that, and the restore of a whole backup
        // ends it: the one it was, or another.
        match create(&roots, "manual", "manual", None, None, &mut Vec::new()).unwrap() {
            CreateOutcome::Refused(why) => assert!(why.starts_with("refused: the restore of \"2026-11-05_101200_manual\" did not finish"), "{why}"),
            CreateOutcome::Created(record) => panic!("{} was taken", record.name),
        }
        entry_with(&roots, name, with_trees(vec![M::File("state/soul.sha256", b"theirs"), M::File("data/wardsondb/seg1", b"THEIR SEG")]));
        assert_eq!(restored(&roots, name), Ok(()));
        let files = tree_files(&roots.parent);
        assert_eq!(files.get("data/wardsondb/seg1").map(String::as_str), Some("THEIR SEG"));
        assert!(!files.contains_key("state/f"), "what the first run had put there is gone");
        assert!(!files.contains_key("state/next-boot"), "and so is the marker");
        assert_eq!(begun_restore(&roots).unwrap(), None);
        assert!(end_restore(&roots).is_err(), "there is none to end");
        fs::remove_dir_all(&roots.parent).unwrap();
    }

    /// The marker says that the restore began before anything is removed, and
    /// it goes when all of it is back and on the disk: what stands on STATE
    /// at each line the restore writes.
    #[test]
    fn a_restore_is_marked_from_its_first_removal_to_its_end() {
        struct Looks<'a> {
            roots: &'a Roots,
            line: String,
            seen: Vec<(String, Option<String>, bool)>,
        }
        impl Write for Looks<'_> {
            fn write(&mut self, text: &[u8]) -> io::Result<usize> {
                for c in String::from_utf8_lossy(text).chars() {
                    if c != '\n' {
                        self.line.push(c);
                    } else if let Some(said) = std::mem::take(&mut self.line).strip_prefix("restore: ") {
                        let first = said.split_whitespace().next().unwrap_or_default().to_string();
                        self.seen.push((first, begun_restore(self.roots).unwrap(), self.roots.state().join("ours").exists()));
                    }
                }
                Ok(text.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let roots = temp_roots("marked");
        populate(&roots);
        fs::write(roots.state().join("ours"), "a file of the machine before").unwrap();
        let name = "2026-11-05_101200_manual";
        entry_with(&roots, name, with_trees(vec![M::File("state/soul.sha256", b"theirs")]));
        let mut looks = Looks { roots: &roots, line: String::new(), seen: Vec::new() };
        let done = restore_with(&roots, name, None, &mut looks, &Spaces { state: &|_: &Path| Ok(Space { block: 4096, bytes: u64::MAX, entries: None }), data: &|_: &Path| Ok(Space { block: 4096, bytes: u64::MAX, entries: None }) }).unwrap();
        assert!(matches!(done, RestoreOutcome::Restored));
        let begun = Some(name.to_string());
        assert_eq!(looks.seen, [("emptying".to_string(), begun.clone(), true), ("unpacking".to_string(), begun, false), ("done".to_string(), None, false)]);
        // Both filesystems are synced behind the last file, and the marker is
        // taken away behind that.
        let code = include_str!("snapshot.rs");
        let body = code.split("\nfn replace(").nth(1).and_then(|rest| rest.split("\n}\n").next()).unwrap();
        assert!(body.find("ar.unpack(").unwrap() < body.find("sync_filesystem(&held)").unwrap(), "{body}");
        assert!(code.contains("    replace(roots, &going, &record, &archive, out)\n        .and_then(|()| end_restore(roots)"));
        fs::remove_dir_all(&roots.parent).unwrap();
    }

    /// The room is asked of each filesystem for its own part, in its blocks
    /// and in the entries of its table; what the restore replaces is free by
    /// then, and what it leaves in place is not.
    #[test]
    fn a_restore_asks_each_filesystem_for_its_part_of_the_room() {
        const BLOCK: u64 = 4096;
        let roots = temp_roots("restore-room");
        let name = "2026-11-05_101200_manual";
        let far = "/embra/workspace/a/target/that/does/not/fit/into/the/entry/of/its/own/link";
        entry_with(
            &roots,
            name,
            vec![
                M::Dir("state"),
                M::File("state/soul.sha256", b"abc"),
                M::File("state/theme", b"paper"),
                M::Dir("data"),
                M::Dir("data/wardsondb"),
                M::Sparse("data/wardsondb/journal", 1 << 32, b"JOURNAL!"),
                M::File("data/wardsondb/seg1", &[7; 5000]),
                M::Link("data/near", "seg1"),
                M::Link("data/far", far),
            ],
        );
        let (state_needs, data_needs) = (3 * BLOCK, (2 + 1 + 2 + 1) * BLOCK);
        let enough = Space { block: BLOCK, bytes: u64::MAX, entries: None };
        let asked = |state: Space, data: Space| {
            let spaces = Spaces { state: &move |_: &Path| Ok(state), data: &move |_: &Path| Ok(data) };
            match restore_with(&roots, name, None, &mut Vec::new(), &spaces).unwrap() {
                RestoreOutcome::Restored => None,
                RestoreOutcome::Refused(why) => Some(why),
            }
        };
        let state = |bytes, entries| asked(Space { block: BLOCK, bytes, entries }, enough);
        let data = |bytes, entries| asked(enough, Space { block: BLOCK, bytes, entries });
        assert_eq!(
            state(state_needs + STATE_RESERVE_BYTES - 1, None).as_deref(),
            Some("restore: STATE has 5 MB free (0 MB freed by the restore); \"2026-11-05_101200_manual\" takes 1 MB of it plus a reserve of 5 MB; nothing was changed")
        );
        assert_eq!(
            state(u64::MAX, Some(2)).as_deref(),
            Some("restore: STATE takes 2 files and directories once the restore has emptied it; \"2026-11-05_101200_manual\" holds 3; nothing was changed")
        );
        assert!(data(data_needs + RESERVE_BYTES - 1, None).is_some_and(|why| why.starts_with("restore: DATA has 256 MB free")), "a hole takes no room, and a block is the least a file takes");
        assert!(data(u64::MAX, Some(5)).is_some_and(|why| why.contains("DATA takes 5 files and directories") && why.contains("holds 6")));
        assert_eq!(fs::read_dir(roots.state()).unwrap().count(), 0, "nothing was begun");
        assert_eq!(asked(Space { block: BLOCK, bytes: state_needs + STATE_RESERVE_BYTES, entries: Some(3) }, Space { block: BLOCK, bytes: data_needs + RESERVE_BYTES, entries: Some(6) }), None);

        // The same machine once more: what the backup put there makes the
        // room for it, and what the machine keeps does not.
        fs::write(roots.state().join("last-known-time"), "time=1\n").unwrap();
        let state_now = freed(&roots.state(), &mut Default::default());
        assert!(state_now.entries == 4 && state_now.bytes >= 2 * 512, "{state_now:?}");
        assert_eq!(state(STATE_RESERVE_BYTES + state_needs - 2 * 512, Some(1)), None, "two files go, and one entry is free");
        assert!(state(STATE_RESERVE_BYTES + state_needs, Some(0)).is_some(), "the saved clock and the directory stay");
        fs::remove_dir_all(&roots.parent).unwrap();
    }

    /// What goes frees the blocks it has: none for a hole, and those of a
    /// file with two names once.
    #[test]
    fn what_a_restore_frees_is_counted_in_blocks_and_each_file_once() {
        let roots = temp_roots("freed");
        let w = roots.data().join(WORKSPACE_DIR);
        fs::create_dir_all(&w).unwrap();
        File::create(w.join("hole")).unwrap().set_len(1 << 40).unwrap();
        fs::write(w.join("one"), vec![7u8; 1 << 20]).unwrap();
        fs::hard_link(w.join("one"), w.join("two")).unwrap();
        File::open(w.join("one")).unwrap().sync_all().unwrap();
        let sum = freed(&w, &mut Default::default());
        assert_eq!(sum.entries, 3, "the directory, the hole and one file under two names");
        assert!(sum.bytes >= 1 << 19 && sum.bytes < 3 << 19, "{sum:?}");
        assert_eq!(freed(&w.join("not there"), &mut Default::default()), Usage::default());
        fs::remove_dir_all(&roots.parent).unwrap();
    }

    /// An archive that is no archive, whose record says that it is what was
    /// written, is no reason to empty anything.
    #[test]
    fn an_archive_that_cannot_be_read_to_its_end_is_refused() {
        let roots = temp_roots("unreadable");
        populate(&roots);
        fake_entry(&roots, "2026-11-05_101200_manual", "manual", None, false);
        let before = tree_files(&roots.parent);
        let said = restored(&roots, "2026-11-05_101200_manual").expect_err("no archive");
        assert!(said.contains("cannot be put back: it is damaged or cut short"), "{said}");
        assert_eq!(tree_files(&roots.parent), before);
        fs::remove_dir_all(&roots.parent).unwrap();
    }

    /// What an archive holds that no filesystem takes, or that is outside
    /// STATE and DATA, is found while everything is still in its place.
    #[test]
    fn what_cannot_be_put_back_is_refused_with_everything_in_place() {
        let long = "x".repeat(256);
        let deep = format!("data/wardsondb/{}", [&"d".repeat(240)[..]; 17].join("/"));
        let named = format!("state/{long}");
        let cases: Vec<(&str, Vec<M>)> = vec![
            ("has a name longer than a file's may be", vec![M::File(&named, b"x")]),
            ("has a path longer than one may be", vec![M::File(&deep, b"x")]),
            ("has a NUL character in its name", vec![M::Named(b"data/wardsondb/seg\0ment", b"x")]),
            ("is a link that leads nowhere", vec![M::Link("state/nowhere", "")]),
            ("is outside state/ and data/", vec![M::File("etc/passwd", b"x")]),
        ];
        for (why, members) in cases {
            let roots = temp_roots("unfit");
            populate(&roots);
            let name = "2026-11-05_101200_manual";
            entry_with(&roots, name, with_trees(members));
            let before = tree_files(&roots.parent);
            let said = restored(&roots, name).expect_err(why);
            assert!(said.contains(why) && said.ends_with("; nothing was changed"), "{why}: {said}");
            assert_eq!(tree_files(&roots.parent), before, "{why}: nothing was removed for it");
            fs::remove_dir_all(&roots.parent).unwrap();
        }
    }

    #[test]
    fn a_partial_snapshot_is_listed_as_incomplete_and_never_restored() {
        let roots = temp_roots("partial");
        fake_entry(&roots, "2026-11-05_101200_manual", "manual", None, true);
        let listed = list(&roots);
        assert_eq!(listed.len(), 1);
        assert!(!listed[0].complete);
        assert!(listed[0].line().contains("incomplete"));
        let mut out = Vec::new();
        assert!(matches!(restore(&roots, "2026-11-05_101200_manual.partial", None, &mut out).unwrap(), RestoreOutcome::Refused(_)));
        assert!(matches!(restore(&roots, "2026-11-05_101200_manual", None, &mut out).unwrap(), RestoreOutcome::Refused(m) if m.contains("incomplete or missing")));
        assert!(matches!(restore(&roots, "../etc", None, &mut out).unwrap(), RestoreOutcome::Refused(m) if m.contains("not a backup name")));
        assert!(delete(&roots, "2026-11-05_101200_manual.partial").unwrap());
        assert!(!delete(&roots, "2026-11-05_101200_manual").unwrap());
        assert!(delete(&roots, "../etc").is_err());
        fs::remove_dir_all(&roots.parent).unwrap();
    }

    #[test]
    fn rotation_removes_the_oldest_automatic_snapshot_and_never_a_manual_one() {
        let roots = temp_roots("rotate");
        fake_entry(&roots, "2026-11-01_000000_pre-v0.22.0", "pre-v0.22.0", None, false);
        fake_entry(&roots, "2026-11-02_000000_pre-v0.23.0", "pre-v0.23.0", None, false);
        fake_entry(&roots, "2026-11-03_000000_pre-v0.24.0", "pre-v0.24.0", None, false);
        fake_entry(&roots, "2026-10-01_000000_nightly", "nightly", None, false);
        assert_eq!(rotate(&roots).removed, ["2026-11-01_000000_pre-v0.22.0"]);
        let names: Vec<String> = list(&roots).into_iter().map(|e| e.name).collect();
        assert_eq!(names, vec!["2026-11-03_000000_pre-v0.24.0", "2026-11-02_000000_pre-v0.23.0", "2026-10-01_000000_nightly"]);
        assert_eq!(rotate(&roots), Rotated::default());
        fs::remove_dir_all(&roots.parent).unwrap();
    }

    /// The rotation goes by the order the snapshots were taken in. A clock
    /// that ran ahead for a while, and was put right, leaves names that sort
    /// after today's: the snapshot just taken is the newest all the same.
    #[test]
    fn rotation_keeps_the_snapshot_that_was_just_taken_whatever_the_clock_said_before() {
        let roots = temp_roots("rotate-clock");
        populate(&roots);
        fake_entry(&roots, "2096-01-01_000000_pre-v0.22.0", "pre-v0.22.0", None, false);
        fake_entry(&roots, "2096-01-02_000000_pre-v0.23.0", "pre-v0.23.0", None, false);
        let taken = match create(&roots, "pre-v0.24.0", "pending-slot", None, None, &mut Vec::new()).unwrap() {
            CreateOutcome::Created(record) => record.name,
            CreateOutcome::Refused(why) => panic!("refused: {why}"),
        };
        assert_eq!(rotate(&roots), Rotated { removed: vec!["2096-01-01_000000_pre-v0.22.0".to_string()], left: vec![] });
        let mut names: Vec<String> = list(&roots).into_iter().map(|e| e.name).collect();
        names.sort();
        assert_eq!(names, [taken, "2096-01-02_000000_pre-v0.23.0".to_string()], "the oldest of the three is gone");
        fs::remove_dir_all(&roots.parent).unwrap();
    }

    /// A snapshot counts on from the largest number that is here, the
    /// operator's own among them, and one that cannot be removed is named
    /// while the others go.
    #[test]
    fn a_snapshot_that_cannot_be_rotated_away_is_named_and_the_others_go() {
        let roots = temp_roots("rotate-left");
        populate(&roots);
        for name in ["2026-11-01_000000_pre-v0.20.0", "2026-11-02_000000_pre-v0.21.0", "2026-11-03_000000_pre-v0.22.0", "2026-11-04_000000_pre-v0.23.0"] {
            fake_entry(&roots, name, &name[18..], None, false);
        }
        let numbers: Vec<Option<u64>> = ["manual", "pre-v0.24.0"]
            .iter()
            .map(|label| match create(&roots, label, "manual", None, None, &mut Vec::new()).unwrap() {
                CreateOutcome::Created(record) => record.number,
                CreateOutcome::Refused(why) => panic!("refused: {why}"),
            })
            .collect();
        assert_eq!(numbers, [Some(1), Some(2)]);
        let stuck = |dir: &Path| if dir.ends_with("2026-11-02_000000_pre-v0.21.0") { Err(io::Error::from(io::ErrorKind::PermissionDenied)) } else { fs::remove_dir_all(dir) };
        let rotated = rotate_with(&roots, &stuck);
        assert_eq!(rotated.removed, ["2026-11-03_000000_pre-v0.22.0", "2026-11-01_000000_pre-v0.20.0"]);
        assert_eq!(rotated.left, ["2026-11-02_000000_pre-v0.21.0 (permission denied)"]);
        assert_eq!(rotate(&roots).removed, ["2026-11-02_000000_pre-v0.21.0"], "the next rotation takes it");
        let plain = fs::read_to_string(roots.backups.join("2026-11-04_000000_pre-v0.23.0").join(RECORD)).unwrap();
        assert!(!plain.contains("number"), "a record without one is written as before: {plain}");
        fs::remove_dir_all(&roots.parent).unwrap();
    }

    /// A trial's snapshot is taken once for its staging: a try GRUB repeats
    /// finds the one its first try took; a later staging of the same release
    /// (after a rollback, or another build of it), whose label is the same,
    /// takes its own; a trial staged by a release from before stagings
    /// counts any snapshot of the label, as before.
    #[test]
    fn a_trial_snapshot_is_taken_once_for_its_staging_and_a_later_staging_takes_its_own() {
        let roots = temp_roots("staging");
        populate(&roots);
        let first = "0123456789abcdef";
        let record = match create(&roots, "pre-v0.31.0-phase2", "pending-slot", None, Some(first), &mut Vec::new()).unwrap() {
            CreateOutcome::Created(record) => *record,
            CreateOutcome::Refused(why) => panic!("refused: {why}"),
        };
        assert_eq!(record.staging.as_deref(), Some(first));
        let entries = list(&roots);
        assert!(taken_here(&entries, "pre-v0.31.0-phase2", Some(first)), "a try GRUB repeats finds it");
        assert!(!taken_here(&entries, "pre-v0.31.0-phase2", Some("fedcba9876543210")), "a later staging of the release takes its own");
        assert!(taken_here(&entries, "pre-v0.31.0-phase2", None), "a trial staged without a staging");
        assert!(!taken_here(&entries, "pre-v0.32.0-phase2", Some(first)), "another release's label");
        fake_entry(&roots, "2026-12-01_000000_pre-v0.32.0-phase2", "pre-v0.32.0-phase2", None, false);
        assert!(!taken_here(&list(&roots), "pre-v0.32.0-phase2", Some(first)), "a snapshot taken for no staging is no staging's");
        let plain = fs::read_to_string(roots.backups.join("2026-12-01_000000_pre-v0.32.0-phase2").join(RECORD)).unwrap();
        assert!(!plain.contains("staging"), "a record without one is written as before: {plain}");
        fs::remove_dir_all(&roots.parent).unwrap();
    }

    /// An uploaded archive keeps the label it was taken under on another
    /// machine or at another time. It is the operator's: the rotation never
    /// removes it, and it never passes for the snapshot a release takes
    /// before its first run.
    #[test]
    fn an_uploaded_backup_is_never_rotated_and_never_stands_in_for_a_snapshot_taken_here() {
        let roots = temp_roots("uploaded");
        fake_entry_by(&roots, "2026-10-01_000000_pre-v0.21.0", "pre-v0.21.0", UPLOADED, None, false);
        fake_entry_by(&roots, "2026-10-02_000000_pre-v0.24.0", "pre-v0.24.0", UPLOADED, None, false);
        fake_entry(&roots, "2026-11-01_000000_pre-v0.22.0", "pre-v0.22.0", None, false);
        fake_entry(&roots, "2026-11-02_000000_pre-v0.23.0", "pre-v0.23.0", None, false);
        let entries = list(&roots);
        assert_eq!(entries.iter().filter(|e| e.uploaded()).count(), 2);
        assert!(!taken_here(&entries, "pre-v0.24.0", None), "the uploaded one is not this release's snapshot");
        assert!(taken_here(&entries, "pre-v0.23.0", None));
        assert!(!taken_here(&entries, "pre-v0.20.0", None));
        assert_eq!(rotate(&roots), Rotated::default(), "two automatic ones taken here: nothing is over the count");
        fake_entry(&roots, "2026-11-03_000000_pre-v0.24.0", "pre-v0.24.0", None, false);
        assert!(taken_here(&list(&roots), "pre-v0.24.0", None));
        assert_eq!(rotate(&roots).removed, ["2026-11-01_000000_pre-v0.22.0"]);
        let names: Vec<String> = list(&roots).into_iter().map(|e| e.name).collect();
        assert!(names.contains(&"2026-10-01_000000_pre-v0.21.0".to_string()) && names.contains(&"2026-10-02_000000_pre-v0.24.0".to_string()), "{names:?}");
        fs::remove_dir_all(&roots.parent).unwrap();
    }

    #[test]
    fn a_restore_refuses_another_engine_and_a_mismatched_archive() {
        let roots = temp_roots("engine");
        fake_entry(&roots, "2026-11-05_101200_manual", "manual", Some("fjall"), false);
        let mut out = Vec::new();
        assert!(matches!(
            restore(&roots, "2026-11-05_101200_manual", Some(&release("rocksdb")), &mut out).unwrap(),
            RestoreOutcome::Refused(m) if m.contains("fjall") && m.contains("rocksdb")
        ));
        fs::write(roots.backups.join("2026-11-05_101200_manual").join(ARCHIVE), b"changed").unwrap();
        assert!(matches!(
            restore(&roots, "2026-11-05_101200_manual", Some(&release("fjall")), &mut out).unwrap(),
            RestoreOutcome::Refused(m) if m.contains("does not match its record")
        ));
        fs::remove_dir_all(&roots.parent).unwrap();
    }

    #[test]
    fn the_timestamp_is_utc_and_sorts() {
        assert_eq!(utc_stamp(0), "1970-01-01_000000");
        assert_eq!(utc_stamp(951_782_400), "2000-02-29_000000");
        assert_eq!(utc_stamp(1_793_900_000), "2026-11-05_173320");
        assert!(utc_stamp(1_793_900_000) < utc_stamp(1_793_900_001));
    }

    #[test]
    fn the_hashing_writer_counts_and_hashes_what_passes() {
        let mut w = HashingWriter::new(Vec::new());
        w.write_all(b"hello ").unwrap();
        w.write_all(b"world").unwrap();
        let (inner, sha, n) = w.finish();
        assert_eq!(inner, b"hello world");
        assert_eq!(n, 11);
        assert_eq!(sha, "b94d27b9934d3e08a52e52d7da7dabfac484efe37a5380ee9088f7ace2efcde9");
    }

    #[test]
    fn the_workspace_exclusions_keep_the_artifacts_and_drop_the_rest_of_the_build_tree() {
        for kept in [".guardian", ".guardian/target", ".guardian/target/wasm32-unknown-unknown", ".guardian/target/wasm32-unknown-unknown/release", ".guardian/target/wasm32-unknown-unknown/release/t.wasm", ".guardian/tools/t/src/lib.rs", "notes.txt", ".ssh/id_ed25519"] {
            assert!(!workspace_excluded(Path::new(kept)), "{kept} is kept");
        }
        for dropped in [".guardian/target/debug", ".guardian/target/debug/x", ".guardian/target/wasm32-unknown-unknown/release/t.d", ".guardian/target/wasm32-unknown-unknown/release/deps/x.wasm", ".guardian/target/wasm32-unknown-unknown/debug", ".guardian/cargo-home", ".guardian/cargo-home/registry"] {
            assert!(workspace_excluded(Path::new(dropped)), "{dropped} is left out");
        }
        assert!(state_excluded(Path::new("halt_reason")));
        assert!(state_excluded(Path::new("next-boot")));
        assert!(state_excluded(Path::new(embra_boot::clock::LAST_KNOWN_NAME)));
        assert_eq!(embra_boot::clock::LAST_KNOWN_NAME, "last-known-time");
        assert!(["lost+found", "last-known-time", "next-boot"].iter().all(|kept| STATE_KEPT_BY_RESTORE.contains(kept)));
        // The web console's access token is the machine's too: its
        // directory is left out whole and kept by a restore.
        assert_eq!(embra_boot::web_token::DIR_NAME, "web-console");
        assert!(state_excluded(Path::new("web-console")) && STATE_KEPT_BY_RESTORE.contains(&"web-console"));
        assert!(!state_excluded(Path::new("pki/web-console")));
        assert!(!state_excluded(Path::new("pki/halt_reason")));
        assert!(!state_excluded(Path::new("soul.sha256")));
    }

    /// The record names what the snapshot left out of DATA: every entry at
    /// its root but the database's directory and the workspace, the backups
    /// themselves among them, and nothing the snapshot holds.
    #[test]
    fn a_backups_record_names_everything_it_left_out_of_data() {
        let roots = temp_roots("left-out");
        populate(&roots);
        let d = roots.data();
        for dir in ["models", "native-model-cache", "swarm/1f2e3d4c", "lost+found"] {
            fs::create_dir_all(d.join(dir)).unwrap();
        }
        fs::write(d.join("stray.bin"), "x").unwrap();
        let mut out = Vec::new();
        let record = match create(&roots, "manual", "manual", Some(&release("fjall")), None, &mut out).unwrap() {
            CreateOutcome::Created(r) => *r,
            CreateOutcome::Refused(m) => panic!("refused: {m}"),
        };
        let of_data: Vec<&str> = record
            .excluded
            .iter()
            .filter_map(|x| x.strip_prefix("data/"))
            .filter(|x| !x.starts_with(&format!("{WORKSPACE_DIR}/")))
            .collect();
        assert_eq!(of_data, ["backups", "lost+found", "models", "native-model-cache", "stray.bin", "swarm"]);
        // What the archive holds of DATA is the two it takes.
        let mut ar = tar::Archive::new(GzDecoder::new(File::open(roots.backups.join(&record.name).join(ARCHIVE)).unwrap()));
        let held: std::collections::BTreeSet<String> = ar
            .entries()
            .unwrap()
            .filter_map(|e| e.unwrap().path().unwrap().to_string_lossy().strip_prefix("data/").map(|rest| rest.split('/').next().unwrap_or_default().to_string()))
            .filter(|top| !top.is_empty())
            .collect();
        assert_eq!(held, std::collections::BTreeSet::from(DATA_TAKEN.map(String::from)));
        fs::remove_dir_all(&roots.parent).unwrap();
    }

    /// The epoch a machine is in is the machine's own (embraOS-Epoch-Swarm,
    /// experimental): its charter and logs on DATA are in no snapshot, and
    /// a restore leaves them as they are, since a member's log brought back
    /// from an earlier time would have it write a second entry where the
    /// other members hold a first. The operator's switch and the machines
    /// this one was paired with are on STATE: a snapshot holds them and a
    /// restore brings them back. The host's backup script keeps the same
    /// two rules.
    #[test]
    fn the_epoch_a_machine_is_in_is_in_no_snapshot_and_a_restore_leaves_it() {
        let own = Path::new(embra_boot::swarm::DATA_DIR).file_name().and_then(|name| name.to_str()).expect("the swarm's directory on DATA");
        assert_eq!(embra_boot::swarm::DATA_DIR, format!("/embra/data/{own}"));
        // The ledger's database's directory is the machine's own the same
        // way: its streams are numbered and signed here, once.
        let ledger = Path::new(embra_boot::swarm::LEDGER_DATA_DIR).file_name().and_then(|name| name.to_str()).expect("the ledger's database's directory on DATA");
        assert_eq!(embra_boot::swarm::LEDGER_DATA_DIR, format!("/embra/data/{ledger}"));
        assert!(!DATA_TAKEN.iter().any(|taken| Path::new(taken).file_name().and_then(|name| name.to_str()) == Some(ledger) || Path::new(taken).file_name().and_then(|name| name.to_str()) == Some(own)));
        let roots = temp_roots("swarm");
        populate(&roots);
        fs::create_dir_all(roots.data().join(ledger).join("journal")).unwrap();
        fs::write(roots.data().join(ledger).join("journal/0"), "CHANGE-1").unwrap();
        let epoch = roots.data().join(own).join("1f2e3d4c");
        fs::create_dir_all(epoch.join("log")).unwrap();
        fs::write(epoch.join("charter"), "CHARTER").unwrap();
        fs::write(epoch.join("log/0.log"), "ENTRY-1").unwrap();
        let on_state = roots.state().join("swarm");
        fs::create_dir_all(&on_state).unwrap();
        fs::write(on_state.join("settings"), "swarm=on\n").unwrap();
        fs::write(on_state.join("known"), "KNOWN").unwrap();

        let mut out = Vec::new();
        let record = match create(&roots, "manual", "manual", Some(&release("fjall")), None, &mut out).unwrap() {
            CreateOutcome::Created(r) => *r,
            CreateOutcome::Refused(m) => panic!("refused: {m}"),
        };
        let mut ar = tar::Archive::new(GzDecoder::new(File::open(roots.backups.join(&record.name).join(ARCHIVE)).unwrap()));
        let names: Vec<String> = ar.entries().unwrap().map(|e| e.unwrap().path().unwrap().to_string_lossy().to_string()).collect();
        assert!(!names.iter().any(|name| name.starts_with(&format!("data/{own}"))), "nothing of the epoch is in a snapshot: {names:?}");
        assert!(!names.iter().any(|name| name.starts_with(&format!("data/{ledger}"))), "nothing of the ledger's database is in a snapshot: {names:?}");
        assert!(names.iter().any(|name| name == "state/swarm/settings") && names.iter().any(|name| name == "state/swarm/known"), "the switch and the paired machines are: {names:?}");

        // The machine goes on in its epoch, the operator switches the swarm off, and the snapshot is restored.
        fs::write(epoch.join("log/0.log"), "ENTRY-1ENTRY-2").unwrap();
        fs::write(roots.data().join(ledger).join("journal/0"), "CHANGE-1CHANGE-2").unwrap();
        fs::write(on_state.join("settings"), "swarm=off\n").unwrap();
        fs::remove_file(on_state.join("known")).unwrap();
        let mut out = Vec::new();
        assert!(matches!(restore(&roots, &record.name, Some(&release("fjall")), &mut out).unwrap(), RestoreOutcome::Restored));
        let files = tree_files(&roots.parent);
        assert_eq!(files.get(&format!("data/{own}/1f2e3d4c/log/0.log")).map(String::as_str), Some("ENTRY-1ENTRY-2"), "the log is as the machine left it, never an earlier one");
        assert_eq!(files.get(&format!("data/{own}/1f2e3d4c/charter")).map(String::as_str), Some("CHARTER"));
        assert_eq!(files.get(&format!("data/{ledger}/journal/0")).map(String::as_str), Some("CHANGE-1CHANGE-2"), "the ledger is as the machine left it");
        assert_eq!(files.get("state/swarm/settings").map(String::as_str), Some("swarm=on\n"), "the switch is the snapshot's");
        assert_eq!(files.get("state/swarm/known").map(String::as_str), Some("KNOWN"));
        assert!(!state_excluded(Path::new("swarm/known")) && !STATE_KEPT_BY_RESTORE.contains(&"swarm"));
        fs::remove_dir_all(&roots.parent).unwrap();

        // The host's script: the directory on DATA is the machine's own, STATE's is not.
        let script = include_str!("../../../scripts/embraos-backup.sh");
        let list = |name: &str| script.lines().find(|l| l.starts_with(&format!("{name}=("))).unwrap_or_else(|| panic!("the script's {name}")).to_string();
        let words = |line: &str| line.split(['(', ')', ' ']).map(str::to_string).collect::<Vec<_>>();
        assert!(words(&list("DATA_MACHINE_OWN")).iter().any(|word| word == own), "{}", list("DATA_MACHINE_OWN"));
        assert!(words(&list("DATA_MACHINE_OWN")).iter().any(|word| word == ledger), "{}", list("DATA_MACHINE_OWN"));
        assert!(!words(&list("STATE_MACHINE_OWN")).iter().any(|word| word == "swarm"), "{}", list("STATE_MACHINE_OWN"));
    }

    /// What the QNM service learned on a machine (embraOS-QNM,
    /// experimental) is the machine's own, at DATA's root beside the swarm's
    /// files: it is in no snapshot, and a restore leaves it as the machine
    /// has it. Its files are the service's own user's, and a restore writes
    /// as root. The operator's switches are on STATE: a snapshot holds them
    /// and a restore brings them back. The host's backup script keeps the
    /// same two rules.
    #[test]
    fn what_the_qnm_service_learned_is_in_no_snapshot_and_a_restore_leaves_it() {
        let own = Path::new(embra_boot::qnm::STORE_DIR).file_name().and_then(|name| name.to_str()).expect("the QNM service's directory on DATA");
        assert_eq!(embra_boot::qnm::STORE_DIR, format!("/embra/data/{own}"));
        assert!(!DATA_TAKEN.iter().any(|taken| Path::new(taken).file_name().and_then(|name| name.to_str()) == Some(own)));
        let settings = Path::new(embra_boot::qnm::SETTINGS_PATH).strip_prefix("/embra/state").expect("the settings are on STATE").to_path_buf();
        let roots = temp_roots("qnm");
        populate(&roots);
        let soul = roots.data().join(own).join("a".repeat(64));
        fs::create_dir_all(soul.join("checkpoints")).unwrap();
        fs::write(soul.join("checkpoints/active.cbor"), "LEARNED-1").unwrap();
        fs::write(soul.join("replay.ring"), "RING-1").unwrap();
        let on_state = roots.state().join(&settings);
        fs::create_dir_all(on_state.parent().unwrap()).unwrap();
        fs::write(&on_state, "qnm=on\ngate=on\n").unwrap();

        let mut out = Vec::new();
        let record = match create(&roots, "manual", "manual", Some(&release("fjall")), None, &mut out).unwrap() {
            CreateOutcome::Created(r) => *r,
            CreateOutcome::Refused(m) => panic!("refused: {m}"),
        };
        let mut ar = tar::Archive::new(GzDecoder::new(File::open(roots.backups.join(&record.name).join(ARCHIVE)).unwrap()));
        let names: Vec<String> = ar.entries().unwrap().map(|e| e.unwrap().path().unwrap().to_string_lossy().to_string()).collect();
        assert!(!names.iter().any(|name| name.starts_with(&format!("data/{own}"))), "nothing of what the service learned is in a snapshot: {names:?}");
        let in_archive = format!("state/{}", settings.display());
        assert!(names.contains(&in_archive), "the operator's switches are: {names:?}");

        // The service learns on, the operator switches it off, and the snapshot is restored.
        fs::write(soul.join("checkpoints/active.cbor"), "LEARNED-2").unwrap();
        fs::write(&on_state, "qnm=off\n").unwrap();
        let mut out = Vec::new();
        assert!(matches!(restore(&roots, &record.name, Some(&release("fjall")), &mut out).unwrap(), RestoreOutcome::Restored));
        let files = tree_files(&roots.parent);
        let learned = format!("data/{own}/{}/checkpoints/active.cbor", "a".repeat(64));
        assert_eq!(files.get(&learned).map(String::as_str), Some("LEARNED-2"), "what it learned is as the machine left it");
        assert_eq!(files.get(&format!("data/{own}/{}/replay.ring", "a".repeat(64))).map(String::as_str), Some("RING-1"));
        assert_eq!(files.get(&in_archive).map(String::as_str), Some("qnm=on\ngate=on\n"), "the switches are the snapshot's");
        let on_state_root = settings.components().next().and_then(|first| first.as_os_str().to_str()).expect("a directory of STATE");
        assert!(!state_excluded(Path::new(on_state_root)) && !STATE_KEPT_BY_RESTORE.contains(&on_state_root));
        fs::remove_dir_all(&roots.parent).unwrap();

        // The host's script: the directory on DATA is the machine's own, STATE's is not.
        let script = include_str!("../../../scripts/embraos-backup.sh");
        let list = |name: &str| script.lines().find(|l| l.starts_with(&format!("{name}=("))).unwrap_or_else(|| panic!("the script's {name}")).to_string();
        let words = |line: &str| line.split(['(', ')', ' ']).map(str::to_string).collect::<Vec<_>>();
        assert!(words(&list("DATA_MACHINE_OWN")).iter().any(|word| word == own), "{}", list("DATA_MACHINE_OWN"));
        assert!(!words(&list("STATE_MACHINE_OWN")).iter().any(|word| word == on_state_root), "{}", list("STATE_MACHINE_OWN"));
    }

    /// The console login is the instance's, unlike the access token, which
    /// is the machine's: a snapshot holds its record and a restore brings it
    /// back, and so does the host's backup script. A backup from before a
    /// passphrase was set carries none, and its restore leaves none.
    #[test]
    fn a_snapshot_holds_the_console_login_and_a_restore_brings_it_back() {
        let login = embra_boot::console_login::DIR_NAME;
        assert_eq!(login, "console-login");
        assert!(!state_excluded(Path::new(login)), "a snapshot holds the record");
        assert!(!state_excluded(Path::new(&format!("{login}/{}", embra_boot::console_login::RECORD_NAME))));
        assert!(!STATE_KEPT_BY_RESTORE.contains(&login), "a restore brings back the backup's, or none");
        let script = include_str!("../../../scripts/embraos-backup.sh");
        let own = script.lines().find(|l| l.starts_with("STATE_MACHINE_OWN=(")).expect("the script's list of the machine's own entries");
        assert!(!own.contains(login), "{own}");
        assert!(own.contains(embra_boot::web_token::DIR_NAME), "the list read is the one the token is on: {own}");
    }
}
