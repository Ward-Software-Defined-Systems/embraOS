//! Native models (experimental): the files of the catalogue's models on
//! DATA (`embra_boot::native_model`). A model has two, the model file and
//! the file it reads images through, and each is handled alone: a model
//! whose image file is not there runs and reads text. A file is the
//! catalogue's bytes or it is not kept. A file read from standard input (the web
//! console's upload) is hashed while it is written under a `.partial` name;
//! it gets its final name, and the verification record embrad starts a
//! model by, only when its size and its sha256 are the catalogue's. A
//! download (`install`) is written the same way from the catalogue's URL, and
//! what a stopped one left under the `.partial` name is the start of the
//! next: the bytes there are hashed again and the rest is asked for with an
//! HTTP range. `verify` hashes an installed file again and writes that
//! record, or removes a file that is not the catalogue's.
//!
//! One job at a time: a lock in the models directory, held until the job
//! ends. DATA's reserve stays free, as beside a snapshot.
//!
//! The models are in no snapshot and no restore touches them: `snapshot`
//! names the two directories of DATA it holds, and this is neither. A model
//! is downloaded again, not backed up.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use embra_boot::native_model::{self as native, CatalogueFile, Installed, NativeModel, Part, Verified};
use sha2::{Digest, Sha256};

use crate::fetch::{self, Opened};
use crate::paths::RESERVE_BYTES;
use crate::snapshot::{Roots, enough_space, free_bytes, sync_dir, tree_bytes};
use crate::Outcome;

/// The models' directory under DATA.
const MODELS_SUBDIR: &str = "models";
/// The reads from a source and from a file, one buffer at a time.
const CHUNK: usize = 4 * 1024 * 1024;
/// DATA's free space is looked at again each time this much has been written.
const RESERVE_CHECK_EVERY: u64 = 32 * 1024 * 1024;
/// A progress line each time this many percent more of a file are done.
const PROGRESS_STEP: u64 = 5;
/// The requests one download makes at most. Each after the first asks for
/// the rest, and only when the one before brought bytes.
const REQUESTS_MAX: u32 = 20;

/// The models' directory: `native::MODELS_DIR` in the OS.
pub fn models_dir(roots: &Roots) -> PathBuf {
    roots.data().join(MODELS_SUBDIR)
}

/// The settings embrad follows: `native::SETTINGS_PATH` in the OS.
fn settings_path(roots: &Roots) -> PathBuf {
    roots.state().join("native-model").join("settings")
}

/// The operator's acceptances of the models' terms: `native::TERMS_DIR` in
/// the OS.
fn terms_dir(roots: &Roots) -> PathBuf {
    native::terms_dir(&settings_path(roots))
}

/// A model that comes with a policy on its use is brought onto a machine
/// only after the operator accepted that policy there (the brain records
/// it: `/native accept`, or the wizard's question). Every way a file comes
/// in passes here: a download and an upload are both this program's. `None`
/// when nothing stands in the way.
fn terms_refusal(roots: &Roots, model: &NativeModel) -> Option<Outcome> {
    if native::terms_settled(model, &terms_dir(roots)) {
        return None;
    }
    native::terms_open_words(model).map(|words| Outcome::Refused(format!("refused: {words}; nothing was changed")))
}

fn mb(bytes: u64) -> u64 {
    bytes / (1024 * 1024)
}

/// When DATA's free space is looked at, and by what: a test stands in for
/// the filesystem.
pub struct Limits<'a> {
    pub check_every: u64,
    pub free: &'a dyn Fn(&Path) -> io::Result<u64>,
}

/// One job at a time: the models' lock (`native::job_lock`), the kernel's,
/// which goes when the job ends, however it ends. embrad and the brain ask
/// about it to say that a model is being installed.
pub struct JobLock {
    _file: File,
}

/// Take the lock, or say that another job holds it.
pub fn job_lock(models: &Path) -> Result<JobLock, Outcome> {
    match native::job_lock(models) {
        Ok(Some(file)) => Ok(JobLock { _file: file }),
        Ok(None) => Err(Outcome::Refused(
            "refused: another model job is running (an install, an import, a check or a removal); it has to end first".to_string(),
        )),
        Err(e) => Err(Outcome::Failed(format!("the lock under {}: {e}", models.display()))),
    }
}

/// One file of a model: what a job reads, writes, hashes and records.
#[derive(Clone, Copy)]
struct Target<'a> {
    model: &'a NativeModel,
    part: Part,
    /// The file as the catalogue names it.
    file: CatalogueFile,
}

impl<'a> Target<'a> {
    fn of(model: &'a NativeModel, part: Part) -> Self {
        Target { model, part, file: model.part(part) }
    }

    /// What a line about this file begins with: the model's id, and for the
    /// image file that it is that one. The model file's lines are as they
    /// were before a model had two files.
    fn tag(&self) -> String {
        match self.part {
            Part::Model => self.model.id.to_string(),
            Part::Images => format!("{} image file", self.model.id),
        }
    }

    /// What the file is called in a sentence.
    fn name(&self) -> String {
        match self.part {
            Part::Model => self.model.label.to_string(),
            Part::Images => format!("the image file of {}", self.model.label),
        }
    }

    fn path(&self, models: &Path) -> PathBuf {
        self.model.path_of(self.part, models)
    }

    fn partial(&self, models: &Path) -> PathBuf {
        self.model.partial_of(self.part, models)
    }

    fn verified(&self, models: &Path) -> PathBuf {
        self.model.verified_of(self.part, models)
    }

    fn installed(&self, models: &Path) -> Installed {
        native::installed_part(self.model, self.part, models)
    }
}

/// A progress line each [`PROGRESS_STEP`] percent of a file: twenty a file
/// at most, whatever its size and the speed.
struct Progress<'a> {
    target: Target<'a>,
    verb: &'static str,
    next: u64,
}

impl<'a> Progress<'a> {
    fn new(target: Target<'a>, verb: &'static str, done: u64) -> Self {
        let mut progress = Progress { target, verb, next: 0 };
        progress.next = progress.step_after(done);
        progress
    }

    fn percent(&self, done: u64) -> u64 {
        (u128::from(done) * 100 / u128::from(self.target.file.bytes.max(1))) as u64
    }

    fn step_after(&self, done: u64) -> u64 {
        (self.percent(done) / PROGRESS_STEP + 1) * PROGRESS_STEP
    }

    fn at(&mut self, done: u64, out: &mut dyn Write) {
        if self.percent(done) >= self.next && done < self.target.file.bytes {
            let _ = writeln!(
                out,
                "{}: {} {} of {} MB ({}%)",
                self.target.tag(),
                self.verb,
                mb(done),
                mb(self.target.file.bytes),
                self.percent(done)
            );
            self.next = self.step_after(done);
        }
    }
}

/// How a copy into a model's file ended.
enum Copied {
    /// The catalogue's size arrived and the source ended there.
    Whole,
    /// The source ended early, after so many bytes.
    Short(u64),
    /// The source runs past the catalogue's size.
    Long,
    /// DATA fell under its reserve: so many bytes are free.
    Reserve(u64),
    /// The source failed after so many bytes.
    Source(u64, io::Error),
    /// This machine's disk refused a write.
    Disk(io::Error),
}

/// What a copy into a model's file is for: the file, DATA and how its
/// reserve is watched, and the word a progress line says the bytes were.
struct CopyJob<'a> {
    target: Target<'a>,
    limits: &'a Limits<'a>,
    data: &'a Path,
    verb: &'static str,
}

/// Copy `source` to the end of `dest`, which holds `done` bytes that
/// `hasher` has seen: no more than the catalogue's size, hashed as written,
/// DATA's reserve looked at as it goes.
fn copy_hashed(job: &CopyJob, source: &mut dyn Read, dest: &mut File, hasher: &mut Sha256, mut done: u64, out: &mut dyn Write) -> Copied {
    let (bytes, limits) = (job.target.file.bytes, job.limits);
    let mut buf = vec![0u8; CHUNK];
    let mut progress = Progress::new(job.target, job.verb, done);
    let mut next_check = done.saturating_add(limits.check_every);
    loop {
        let n = match source.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Copied::Source(done, e),
        };
        if done + n as u64 > bytes {
            return Copied::Long;
        }
        if let Err(e) = dest.write_all(&buf[..n]) {
            return Copied::Disk(e);
        }
        hasher.update(&buf[..n]);
        done += n as u64;
        progress.at(done, out);
        if done >= next_check {
            next_check = done.saturating_add(limits.check_every);
            if let Ok(free) = (limits.free)(job.data)
                && free < RESERVE_BYTES
            {
                return Copied::Reserve(free);
            }
        }
    }
    if done < bytes { Copied::Short(done) } else { Copied::Whole }
}

/// Feed `hasher` the first `len` bytes of `path`, with progress lines.
fn hash_into(hasher: &mut Sha256, path: &Path, len: u64, target: Target, out: &mut dyn Write) -> io::Result<()> {
    let mut file = File::open(path)?;
    let mut buf = vec![0u8; CHUNK];
    let mut progress = Progress::new(target, "checked", 0);
    let mut done: u64 = 0;
    while done < len {
        let want = (len - done).min(buf.len() as u64) as usize;
        let n = match file.read(&mut buf[..want]) {
            Ok(0) => {
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, format!("it ended after {done} of {len} bytes")));
            }
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        hasher.update(&buf[..n]);
        done += n as u64;
        progress.at(done, out);
    }
    Ok(())
}

/// What a check of an installed file found.
enum Checked {
    /// The catalogue's file, with its sha256: its record is written.
    Catalogue(String),
    /// Another file, removed with its record: how it differs.
    Removed(String),
}

/// Hash the installed file. The catalogue's gets its record; any other is
/// removed.
fn check_file(target: Target, models: &Path, out: &mut dyn Write) -> Result<Checked, String> {
    let (path, file) = (target.path(models), target.file);
    let len = fs::metadata(&path).map_err(|e| format!("{}: {e}", path.display()))?.len();
    let removed = |why: String| {
        let _ = fs::remove_file(&path);
        let _ = fs::remove_file(target.verified(models));
        Ok(Checked::Removed(why))
    };
    if len != file.bytes {
        return removed(format!("{} is {len} bytes and the catalogue's file is {}", file.file, file.bytes));
    }
    let _ = writeln!(out, "{}: checking {} ({} MB)", target.tag(), file.file, mb(file.bytes));
    let mut hasher = Sha256::new();
    hash_into(&mut hasher, &path, len, target, out).map_err(|e| format!("reading {}: {e}", path.display()))?;
    let sha256 = hex::encode(hasher.finalize());
    if sha256 != file.sha256 {
        return removed(format!("the sha256 of {} is {}…, not {}…", file.file, &sha256[..16], &file.sha256[..16]));
    }
    record(target, models)?;
    Ok(Checked::Catalogue(sha256))
}

/// Give a whole, hashed `.partial` its final name and write the record that
/// vouches for it: synced, renamed, the directory synced, then the record.
/// A crash between the two leaves a file without a record, which reads as
/// never checked.
fn adopt(target: Target, models: &Path, partial: File) -> Result<(), String> {
    let (from, to, dir) = (target.partial(models), target.path(models), target.model.dir(models));
    partial.sync_all().map_err(|e| format!("sync {}: {e}", from.display()))?;
    drop(partial);
    fs::rename(&from, &to).map_err(|e| format!("rename {} to {}: {e}", from.display(), to.display()))?;
    sync_dir(&dir).map_err(|e| format!("sync {}: {e}", dir.display()))?;
    record(target, models)
}

/// Write the verification record of the file as it stands now.
fn record(target: Target, models: &Path) -> Result<(), String> {
    let (path, dir) = (target.path(models), target.model.dir(models));
    let meta = fs::metadata(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    native::write_verified(&target.verified(models), &Verified::of_part(target.model, target.part, &meta))
        .map_err(|e| format!("write {}: {e}", target.verified(models).display()))?;
    sync_dir(&dir).map_err(|e| format!("sync {}: {e}", dir.display()))
}

/// What a model's coming leaves on DATA, against what a snapshot of STATE
/// and DATA needs: an update takes one before a new release first runs, and
/// a DATA filled with models would refuse it. Said, never enforced.
fn space_note(roots: &Roots, limits: &Limits) -> Option<String> {
    let free = (limits.free)(&roots.data()).ok()?;
    let plan = crate::snapshot::plan(roots).ok()?;
    let mut note = format!(
        "DATA has {} MB free; a snapshot of STATE and DATA needs {} MB plus a reserve of {} MB",
        mb(free),
        mb(plan.bytes),
        mb(RESERVE_BYTES)
    );
    if !enough_space(free, plan.bytes, RESERVE_BYTES) {
        note.push_str(
            ". WARNING: the snapshot an update takes before a new release first runs would be refused until space is freed (/backup delete, /native remove)",
        );
    }
    Some(note)
}

/// The state of one of a model's files as the listing says it. A file that
/// is not whole is called that and no more: a job may be writing it at this
/// moment (the list takes no lock), and whoever shows the list says which
/// job runs.
fn state_words(target: Target, models: &Path) -> String {
    match target.installed(models) {
        Installed::No => "not installed".to_string(),
        Installed::Partial(bytes) => format!("incomplete, {} of {} MB are there", mb(bytes), mb(target.file.bytes)),
        // What puts it right is said with it: after an update whose
        // catalogue has other files for the model, this is the line the
        // operator reads first.
        Installed::Unverified(reason) => format!("installed, not usable: {reason} (installing the model again checks it, and replaces a file that is not this release's)"),
        Installed::Verified => "installed".to_string(),
    }
}

/// What the listing says of a model: how its model file stands, and its
/// image file when that is another matter. A model that is installed with
/// its image file is "installed", as before a model had two files.
fn model_words(model: &NativeModel, models: &Path) -> String {
    let (file, images) = (Target::of(model, Part::Model), Target::of(model, Part::Images));
    let mut words = state_words(file, models);
    match (file.installed(models), images.installed(models)) {
        // Both, or a model file that says it all by itself.
        (Installed::Verified, Installed::Verified) | (Installed::No | Installed::Partial(_) | Installed::Unverified(_), Installed::No) => {}
        (Installed::Verified, Installed::No) => {
            words.push_str(&format!(
                ", text only: its image file ({} MB) is not installed (installing the model again fetches it)",
                mb(images.file.bytes)
            ));
        }
        (_, Installed::Partial(_) | Installed::Unverified(_) | Installed::Verified) => {
            words.push_str(&format!("; its image file: {}", state_words(images, models)));
        }
    }
    words
}

/// `model-list`: a line a model of the catalogue, a line for each
/// directory another release's models left ([`native::others`]), then
/// DATA's free space. A model's licence stands with the policy on its use,
/// when it comes with one, and a policy that is not accepted on this
/// machine is said.
pub fn list_command(roots: &Roots, out: &mut impl Write) -> Outcome {
    let models = models_dir(roots);
    let terms = terms_dir(roots);
    for model in &native::CATALOGUE {
        let open = match native::terms_settled(model, &terms) {
            true => String::new(),
            false => format!("; its terms are not accepted here (/native terms {})", model.id),
        };
        let _ = writeln!(
            out,
            "{}  {} ({}, {} MB and {} MB for images, {}): {}{open}",
            model.id,
            model.label,
            model.quantisation,
            mb(model.bytes),
            mb(model.images.bytes),
            model.licence_words(),
            model_words(model, &models)
        );
    }
    for name in native::others(&models) {
        let _ = writeln!(out, "{name}  not a model of this release's catalogue: its files, {} MB, are removed with /native remove {name}", mb(tree_bytes(&models.join(&name))));
    }
    if let Ok(free) = free_bytes(&roots.data()) {
        let _ = writeln!(out, "DATA has {} MB free", mb(free));
    }
    Outcome::Done
}

/// `model-import <id> [images]`: one of the model's files read from `source`
/// (standard input: the web console's upload).
pub fn import_command(roots: &Roots, model: &NativeModel, part: Part, source: impl Read, out: &mut impl Write) -> Outcome {
    import_with(roots, model, part, source, out, &Limits { check_every: RESERVE_CHECK_EVERY, free: &free_bytes })
}

pub fn import_with(roots: &Roots, model: &NativeModel, part: Part, mut source: impl Read, out: &mut impl Write, limits: &Limits) -> Outcome {
    if let Some(refused) = terms_refusal(roots, model) {
        return refused;
    }
    let models = models_dir(roots);
    let _lock = match job_lock(&models) {
        Ok(lock) => lock,
        Err(outcome) => return outcome,
    };
    let target = Target::of(model, part);
    let file = target.file;
    if target.installed(&models) == Installed::Verified {
        return Outcome::Nothing(format!("{} is installed and verified; nothing to do", target.tag()));
    }
    let partial_path = target.partial(&models);
    if let Err(e) = fs::create_dir_all(model.dir(&models)) {
        return Outcome::Failed(format!("create {}: {e}", model.dir(&models).display()));
    }
    // What an earlier download left gives way: this brings the whole file.
    let _ = fs::remove_file(&partial_path);
    let free = match (limits.free)(&roots.data()) {
        Ok(free) => free,
        Err(e) => return Outcome::Failed(format!("free space of {}: {e}", roots.data().display())),
    };
    if !enough_space(free, file.bytes, RESERVE_BYTES) {
        return Outcome::Refused(format!(
            "refused: DATA has {} MB free; {} needs {} MB plus a reserve of {} MB",
            mb(free),
            target.name(),
            mb(file.bytes),
            mb(RESERVE_BYTES)
        ));
    }
    let mut partial = match File::create(&partial_path) {
        Ok(file) => file,
        Err(e) => return Outcome::Failed(format!("create {}: {e}", partial_path.display())),
    };
    let _ = writeln!(out, "{}: reading {} ({} MB)", target.tag(), file.file, mb(file.bytes));
    let mut hasher = Sha256::new();
    let data = roots.data();
    let job = CopyJob { target, limits, data: &data, verb: "read" };
    let copied = copy_hashed(&job, &mut source, &mut partial, &mut hasher, 0, out);
    let nothing_kept = |outcome: Outcome| {
        let _ = fs::remove_file(&partial_path);
        outcome
    };
    match copied {
        Copied::Whole => {}
        Copied::Short(got) => {
            return nothing_kept(Outcome::Refused(format!(
                "refused: the file ended after {got} of {} bytes; nothing of it is kept",
                file.bytes
            )));
        }
        Copied::Long => {
            return nothing_kept(Outcome::Refused(format!(
                "refused: the file runs past {} bytes, the size of {}; nothing of it is kept",
                file.bytes, file.file
            )));
        }
        Copied::Reserve(free) => {
            return nothing_kept(Outcome::Refused(format!(
                "refused: DATA is down to {} MB free and its reserve of {} MB stays; nothing of the file is kept",
                mb(free),
                mb(RESERVE_BYTES)
            )));
        }
        Copied::Source(got, e) => {
            return nothing_kept(Outcome::Failed(format!("reading the file failed after {got} bytes: {e}; nothing of it is kept")));
        }
        Copied::Disk(e) => return nothing_kept(Outcome::Failed(format!("writing {}: {e}", partial_path.display()))),
    }
    let sha256 = hex::encode(hasher.finalize());
    if sha256 != file.sha256 {
        return nothing_kept(Outcome::Refused(format!(
            "refused: the file has the size of {} and its sha256 is {}…, not {}…; nothing of it is kept",
            file.file,
            &sha256[..16],
            &file.sha256[..16]
        )));
    }
    if let Err(reason) = adopt(target, &models, partial) {
        return Outcome::Failed(reason);
    }
    let _ = writeln!(out, "{}: installed and verified ({} MB, sha256 {}…)", target.tag(), mb(file.bytes), &sha256[..16]);
    if part == Part::Model && Target::of(model, Part::Images).installed(&models) != Installed::Verified {
        let _ = writeln!(
            out,
            "{}: it reads text alone until its image file is there too ({}, {} MB)",
            model.id,
            model.images.file,
            mb(model.images.bytes)
        );
    }
    if let Some(note) = space_note(roots, limits) {
        let _ = writeln!(out, "{note}");
    }
    Outcome::Done
}

/// `model-verify <id>`: the installed files hashed again. The catalogue's
/// file gets its record; any other is removed.
pub fn verify_command(roots: &Roots, model: &NativeModel, out: &mut impl Write) -> Outcome {
    let models = models_dir(roots);
    let _lock = match job_lock(&models) {
        Ok(lock) => lock,
        Err(outcome) => return outcome,
    };
    if !model.file_path(&models).is_file() {
        return Outcome::Refused(format!("refused: {} is not installed", model.id));
    }
    for part in Part::ALL {
        let target = Target::of(model, part);
        if !target.path(&models).is_file() {
            // The image file is not there: nothing of it to check.
            continue;
        }
        match check_file(target, &models, out) {
            Ok(Checked::Catalogue(sha256)) => {
                let _ = writeln!(out, "{}: verified ({} MB, sha256 {}…)", target.tag(), mb(target.file.bytes), &sha256[..16]);
            }
            Ok(Checked::Removed(why)) => {
                return Outcome::Failed(format!("{why}: it is not this release's file of {} and was removed. Install {} again", model.label, model.id));
            }
            Err(reason) => return Outcome::Failed(reason),
        }
    }
    Outcome::Done
}

/// The names a model's directory may hold: its two files, what a download
/// of each is called until it is whole, and their two records.
fn own_names(model: &NativeModel, models: &Path) -> Vec<std::ffi::OsString> {
    Part::ALL
        .into_iter()
        .flat_map(|part| [model.path_of(part, models), model.partial_of(part, models), model.verified_of(part, models)])
        .filter_map(|path| path.file_name().map(|name| name.to_os_string()))
        .collect()
}

/// Remove what stands in a model's directory under another name: a file of
/// a release whose catalogue named the model's files otherwise. Such a file
/// is nothing this release loads, and a model file is gigabytes. A record
/// that was being written (`.tmp`) is left to its writer.
fn remove_other_releases_files(model: &NativeModel, models: &Path, out: &mut dyn Write) {
    let own = own_names(model, models);
    let Ok(entries) = fs::read_dir(model.dir(models)) else { return };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let is_file = entry.file_type().is_ok_and(|kind| kind.is_file());
        if !is_file || own.contains(&name) || name.to_string_lossy().ends_with(".tmp") {
            continue;
        }
        let bytes = entry.metadata().map(|meta| meta.len()).unwrap_or(0);
        if fs::remove_file(entry.path()).is_ok() {
            let _ = writeln!(
                out,
                "{}: removed {} ({} MB), a file of another release of embraOS",
                model.id,
                name.to_string_lossy(),
                mb(bytes)
            );
        }
    }
}

/// `model-install <id>`: the model's two files downloaded from the
/// catalogue's URLs, the model file first.
pub fn install_command(roots: &Roots, model: &NativeModel, out: &mut impl Write) -> Outcome {
    install_from(roots, model, &|part| model.url_of(part), out, &Limits { check_every: RESERVE_CHECK_EVERY, free: &free_bytes })
}

/// The install, from wherever `url_of` says each file is. A file that is
/// installed is left alone; nothing at all to do is said as that. The model
/// file comes first and decides: without it nothing is installed. An image
/// file that does not come leaves the model installed, and the failure says
/// that it reads text alone until an install brings it.
pub fn install_from(roots: &Roots, model: &NativeModel, url_of: &dyn Fn(Part) -> String, out: &mut impl Write, limits: &Limits) -> Outcome {
    if let Some(refused) = terms_refusal(roots, model) {
        return refused;
    }
    let models = models_dir(roots);
    let _lock = match job_lock(&models) {
        Ok(lock) => lock,
        Err(outcome) => return outcome,
    };
    remove_other_releases_files(model, &models, out);
    let mut brought = false;
    for part in Part::ALL {
        let target = Target::of(model, part);
        match install_file(roots, &models, target, &url_of(part), out, limits) {
            Outcome::Done => brought = true,
            Outcome::Nothing(_) => {}
            Outcome::Refused(reason) if part == Part::Images => {
                return Outcome::Refused(format!("{reason}. {} is installed and reads text alone until its image file is", model.label));
            }
            Outcome::Failed(reason) if part == Part::Images => {
                return Outcome::Failed(format!(
                    "{reason}. {} is installed and reads text alone until its image file is: installing it again fetches the file",
                    model.label
                ));
            }
            other => return other,
        }
    }
    if !brought {
        return Outcome::Nothing(format!("{} is installed and verified; nothing to do", model.id));
    }
    if let Some(note) = space_note(roots, limits) {
        let _ = writeln!(out, "{note}");
    }
    Outcome::Done
}

/// One file's download, under the job's lock. A file that is there is
/// checked first and nothing is asked for when it is the catalogue's. What
/// an earlier download left under the `.partial` name is hashed again and
/// the rest asked for with a range; a source that takes no range sends the
/// whole again, once. A connection that ends early is followed by a request
/// for the rest as long as it brought bytes, [`REQUESTS_MAX`] requests at
/// most; what arrived stays for the next run. The whole file's sha256
/// decides: the catalogue's, or nothing is kept.
fn install_file(roots: &Roots, models: &Path, target: Target, url: &str, out: &mut dyn Write, limits: &Limits) -> Outcome {
    let (model, file, tag) = (target.model, target.file, target.tag());
    match target.installed(models) {
        Installed::Verified => return Outcome::Nothing(format!("{tag} is installed and verified; nothing to do")),
        Installed::Unverified(reason) => {
            let _ = writeln!(out, "{tag}: a file is there ({reason})");
            match check_file(target, models, out) {
                Ok(Checked::Catalogue(sha256)) => {
                    let _ = writeln!(out, "{tag}: it is the catalogue's file; verified ({} MB, sha256 {}…)", mb(file.bytes), &sha256[..16]);
                    return Outcome::Done;
                }
                Ok(Checked::Removed(why)) => {
                    // Another file, or the file another release of embraOS
                    // had for the model under the same name.
                    let _ = writeln!(out, "{tag}: {why}: it is not this release's file of {} and was removed", model.label);
                }
                Err(reason) => return Outcome::Failed(reason),
            }
        }
        Installed::Partial(_) | Installed::No => {}
    }
    let partial_path = target.partial(models);
    if let Err(e) = fs::create_dir_all(model.dir(models)) {
        return Outcome::Failed(format!("create {}: {e}", model.dir(models).display()));
    }
    let mut partial = match OpenOptions::new().create(true).append(true).open(&partial_path) {
        Ok(file) => file,
        Err(e) => return Outcome::Failed(format!("open {}: {e}", partial_path.display())),
    };
    let io_failed = |what: &str, e: io::Error| Outcome::Failed(format!("{what} {}: {e}", partial_path.display()));
    let mut done = match partial.metadata() {
        Ok(meta) => meta.len(),
        Err(e) => return io_failed("read", e),
    };
    let mut hasher = Sha256::new();
    if done > file.bytes {
        let _ = writeln!(out, "{tag}: what an earlier download left is larger than the file; starting again");
        if let Err(e) = partial.set_len(0) {
            return io_failed("empty", e);
        }
        done = 0;
    } else if done > 0 {
        let _ = writeln!(out, "{tag}: {} of {} MB are there from an earlier download; checking them", mb(done), mb(file.bytes));
        if let Err(e) = hash_into(&mut hasher, &partial_path, done, target, out) {
            return io_failed("read", e);
        }
    }
    // An empty `.partial` is no download: it goes when the job ends without a byte.
    let ended = |done: u64, outcome: Outcome| {
        if done == 0 {
            let _ = fs::remove_file(&partial_path);
        }
        outcome
    };
    let data = roots.data();
    let free = match (limits.free)(&data) {
        Ok(free) => free,
        Err(e) => return ended(done, Outcome::Failed(format!("free space of {}: {e}", data.display()))),
    };
    if !enough_space(free, file.bytes - done, RESERVE_BYTES) {
        let what = if done > 0 { format!("the rest of {}", target.name()) } else { target.name() };
        return ended(
            done,
            Outcome::Refused(format!(
                "refused: DATA has {} MB free; {what} needs {} MB plus a reserve of {} MB",
                mb(free),
                mb(file.bytes - done),
                mb(RESERVE_BYTES)
            )),
        );
    }
    let another_size = |size: u64| {
        Outcome::Failed(format!(
            "the source's file is {size} bytes and the catalogue's {} is {}; nothing was downloaded",
            file.file, file.bytes
        ))
    };
    if done < file.bytes {
        let _ = writeln!(out, "{tag}: downloading {} ({} MB) from {url}", file.file, mb(file.bytes));
    }
    let client = match fetch::client(url) {
        Ok(client) => client,
        Err(reason) => return ended(done, Outcome::Failed(reason)),
    };
    let stopped = |got: u64, why: &str| {
        Outcome::Failed(if got == 0 {
            format!("the download stopped before any of its {} bytes came: {why}", file.bytes)
        } else {
            format!(
                "the download stopped after {got} of {} bytes: {why}. What arrived is kept, and installing again asks for the rest",
                file.bytes
            )
        })
    };
    let (mut requests, mut sent_whole_again) = (0u32, false);
    while done < file.bytes {
        requests += 1;
        let mut before = done;
        let mut body = match fetch::open_from(&client, url, done) {
            Ok(Opened::Rest { body, total }) => {
                if total != file.bytes {
                    return ended(done, another_size(total));
                }
                body
            }
            Ok(Opened::Whole { body, length }) => {
                if let Some(length) = length.filter(|length| *length != file.bytes) {
                    return ended(done, another_size(length));
                }
                if done > 0 {
                    if sent_whole_again {
                        return Outcome::Failed(format!(
                            "the source takes no ranges and the download stopped again, after {done} of {} bytes; what arrived is kept",
                            file.bytes
                        ));
                    }
                    let _ = writeln!(out, "{tag}: the source takes no ranges; the file comes again from its first byte");
                    if let Err(e) = partial.set_len(0) {
                        return io_failed("empty", e);
                    }
                    (done, before, hasher, sent_whole_again) = (0, 0, Sha256::new(), true);
                }
                body
            }
            Err(reason) => return ended(done, if done > 0 { stopped(done, &reason) } else { Outcome::Failed(reason) }),
        };
        let job = CopyJob { target, limits, data: &data, verb: "downloaded" };
        let (got, why) = match copy_hashed(&job, &mut body, &mut partial, &mut hasher, done, out) {
            Copied::Whole => {
                done = file.bytes;
                continue;
            }
            Copied::Short(got) => (got, "the connection ended".to_string()),
            Copied::Source(got, e) => (got, format!("the connection failed ({})", fetch::body_failure(&e))),
            Copied::Long => {
                let _ = fs::remove_file(&partial_path);
                return Outcome::Failed(format!(
                    "the source sent more than {} bytes, the size of {}; nothing of it is kept",
                    file.bytes, file.file
                ));
            }
            Copied::Reserve(free) => {
                return Outcome::Refused(format!(
                    "refused: DATA is down to {} MB free and its reserve of {} MB stays; what arrived is kept (/native remove frees it)",
                    mb(free),
                    mb(RESERVE_BYTES)
                ));
            }
            Copied::Disk(e) => return io_failed("write", e),
        };
        done = got;
        if got == before || requests >= REQUESTS_MAX {
            return ended(done, stopped(got, &why));
        }
        let _ = writeln!(out, "{tag}: {why} after {} of {} MB; asking for the rest", mb(got), mb(file.bytes));
    }
    let sha256 = hex::encode(hasher.finalize());
    if sha256 != file.sha256 {
        let _ = fs::remove_file(&partial_path);
        return Outcome::Failed(format!(
            "the download has the size of {} and its sha256 is {}…, not {}…; nothing of it is kept. Install {} again",
            file.file,
            &sha256[..16],
            &file.sha256[..16],
            model.id
        ));
    }
    if let Err(reason) = adopt(target, models, partial) {
        return Outcome::Failed(reason);
    }
    let _ = writeln!(out, "{tag}: installed and verified ({} MB, sha256 {}…)", mb(file.bytes), &sha256[..16]);
    Outcome::Done
}

/// `model-remove <id>`: the model's directory, with whatever of it is
/// there. Refused for the model the settings keep loaded.
pub fn remove_command(roots: &Roots, model: &NativeModel, out: &mut impl Write) -> Outcome {
    if let Ok(Some(wanted)) = native::read_settings(&settings_path(roots))
        && wanted.model.id == model.id
    {
        return Outcome::Refused(format!("refused: the settings ask for {} to be kept loaded; free it first (/native off)", model.id));
    }
    let models = models_dir(roots);
    let _lock = match job_lock(&models) {
        Ok(lock) => lock,
        Err(outcome) => return outcome,
    };
    let dir = model.dir(&models);
    if !dir.exists() {
        return Outcome::Nothing(format!("{} is not installed; nothing to do", model.id));
    }
    let freed = tree_bytes(&dir);
    if let Err(e) = fs::remove_dir_all(&dir) {
        return Outcome::Failed(format!("remove {}: {e}", dir.display()));
    }
    let _ = sync_dir(&models);
    let _ = writeln!(out, "{}: removed, {} MB freed", model.id, mb(freed));
    Outcome::Done
}

/// `model-remove-other <name>`: a directory under the models' that is no
/// model of this release's catalogue, with whatever is in it: what a
/// release whose catalogue has that model left ([`native::others`]). This
/// release's embrad takes no settings that name such a model, so none of
/// its model servers reads the files; the other slot's release, where it
/// has the model, finds them gone and installs them again when asked. A
/// name that is no such directory changes nothing.
pub fn remove_other_command(roots: &Roots, name: &str, out: &mut impl Write) -> Outcome {
    let models = models_dir(roots);
    let _lock = match job_lock(&models) {
        Ok(lock) => lock,
        Err(outcome) => return outcome,
    };
    if !native::others(&models).iter().any(|other| other == name) {
        return Outcome::Nothing(format!("{name}: no directory of that name is under the models' directory; nothing to do"));
    }
    let dir = models.join(name);
    let freed = tree_bytes(&dir);
    if let Err(e) = fs::remove_dir_all(&dir) {
        return Outcome::Failed(format!("remove {}: {e}", dir.display()));
    }
    let _ = sync_dir(&models);
    let _ = writeln!(out, "{name}: removed, {} MB freed", mb(freed));
    Outcome::Done
}

#[cfg(test)]
pub mod test_support {
    use super::*;

    /// A stand-in for a catalogue model whose file is `content`: a test
    /// cannot afford the real ones.
    pub fn tiny(id: &'static str, content: &[u8]) -> NativeModel {
        let leaked = |bytes: &[u8]| -> &'static str { Box::leak(hex::encode(Sha256::digest(bytes)).into_boxed_str()) };
        NativeModel {
            id,
            label: "Tiny",
            file: "tiny.gguf",
            bytes: content.len() as u64,
            sha256: leaked(content),
            images: CatalogueFile { file: "tiny-images.gguf", bytes: IMAGES.len() as u64, sha256: leaked(IMAGES) },
            ..native::CATALOGUE[0]
        }
    }

    /// The file a stand-in model reads images through.
    pub const IMAGES: &[u8] = b"MMPROJ: what a tiny model reads images through";

    /// Room for anything.
    pub fn roomy(_: &Path) -> io::Result<u64> {
        Ok(u64::MAX / 2)
    }

    pub fn words(outcome: &Outcome) -> (&'static str, &str) {
        match outcome {
            Outcome::Done => ("done", ""),
            Outcome::Refused(m) => ("refused", m),
            Outcome::Nothing(m) => ("nothing", m),
            Outcome::Failed(m) => ("failed", m),
        }
    }

    /// The names in a model's directory.
    pub fn names(model: &NativeModel, models: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(model.dir(models))
            .map(|rd| rd.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect())
            .unwrap_or_default();
        names.sort();
        names
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::*;
    use super::*;
    use crate::snapshot::test_support::{populate, release, temp_roots};

    const CONTENT: &[u8] = b"GGUF: sixteen bytes and some more, enough for a few reads";
    const LIMITS: Limits = Limits { check_every: 8, free: &roomy };

    /// The model file alone, from one URL, under the job's lock: what the
    /// tests of a download's own course ask for. It is the function an
    /// install runs for each of a model's files.
    fn install_with(roots: &Roots, model: &NativeModel, url: &str, out: &mut impl Write, limits: &Limits) -> Outcome {
        let models = models_dir(roots);
        let _lock = match job_lock(&models) {
            Ok(lock) => lock,
            Err(outcome) => return outcome,
        };
        install_file(roots, &models, Target::of(model, Part::Model), url, out, limits)
    }

    #[test]
    fn the_directories_are_the_contracts() {
        let os = Roots::os();
        assert_eq!(models_dir(&os), Path::new(native::MODELS_DIR));
        assert_eq!(settings_path(&os), Path::new(native::SETTINGS_PATH));
        assert_eq!(terms_dir(&os), Path::new(native::TERMS_DIR));
    }

    /// A stand-in model that comes with a policy on its use.
    fn with_terms(model: NativeModel) -> NativeModel {
        let policy = native::UsePolicy { name: "Tiny Use Policy", url: "https://example.invalid/policy", reviewed: "January 2, 2026", notice: "Tiny comes with a policy." };
        NativeModel { use_policy: Some(policy), ..model }
    }

    /// A model that comes with a policy on its use is brought in by no way
    /// before the operator accepted that policy on the machine: an upload is
    /// refused before its first byte is read and a download before anybody
    /// is asked, and nothing is written. With the acceptance recorded both
    /// go on. A model with its licence alone never meets the question.
    #[test]
    fn a_model_whose_terms_are_not_accepted_is_neither_imported_nor_downloaded() {
        let roots = temp_roots("model-terms");
        populate(&roots);
        let model = with_terms(tiny("tiny", CONTENT));
        let models = models_dir(&roots);
        let refusal = "refused: tiny comes with its maker's Tiny Use Policy, which is not accepted on this machine: /native terms tiny shows it, and /native accept tiny accepts it; nothing was changed";

        // A source that fails the test when it is read: the refusal comes first.
        struct Never;
        impl Read for Never {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                panic!("the upload was read before the terms were looked at")
            }
        }
        for part in Part::ALL {
            assert_eq!(words(&import_with(&roots, &model, part, Never, &mut Vec::new(), &LIMITS)), ("refused", refusal), "{part:?}");
        }
        assert_eq!(words(&install_from(&roots, &model, &|_| NOBODY.to_string(), &mut Vec::new(), &LIMITS)), ("refused", refusal));
        assert!(!model.dir(&models).exists(), "nothing was made for the model");
        assert_eq!(native::installed(&model, &models), Installed::No);

        // An acceptance of another date of the policy is not this release's.
        fs::create_dir_all(terms_dir(&roots)).unwrap();
        fs::write(native::terms_path(&terms_dir(&roots), &model), "policy=Tiny Use Policy\nreviewed=June 1, 2025\nat=1\nby=console\n").unwrap();
        assert_eq!(words(&import_with(&roots, &model, Part::Model, Never, &mut Vec::new(), &LIMITS)), ("refused", refusal));

        // Accepted: the same upload is taken, and the image file after it.
        native::accept_terms(&model, &terms_dir(&roots), 1_764_183_000, "console").unwrap().unwrap();
        assert_eq!(words(&import_with(&roots, &model, Part::Model, CONTENT, &mut Vec::new(), &LIMITS)), ("done", ""));
        assert_eq!(words(&import_with(&roots, &model, Part::Images, IMAGES, &mut Vec::new(), &LIMITS)), ("done", ""));
        assert_eq!(native::installed(&model, &models), Installed::Verified);
        // And an install finds both there: the question was passed, nobody is asked.
        assert_eq!(
            words(&install_from(&roots, &model, &|_| NOBODY.to_string(), &mut Vec::new(), &LIMITS)),
            ("nothing", "tiny is installed and verified; nothing to do")
        );

        // The licence alone: no record, and nothing asked for.
        let plain = tiny("plain", CONTENT);
        assert_eq!(words(&import_with(&roots, &plain, Part::Model, CONTENT, &mut Vec::new(), &LIMITS)), ("done", ""));
        fs::remove_dir_all(&roots.parent).unwrap();
    }

    #[test]
    fn the_catalogues_file_read_whole_is_installed_with_its_record() {
        let roots = temp_roots("model-import");
        populate(&roots);
        let model = tiny("tiny", CONTENT);
        let models = models_dir(&roots);
        assert_eq!(native::installed(&model, &models), Installed::No);
        let mut out = Vec::new();
        let outcome = import_with(&roots, &model, Part::Model, CONTENT, &mut out, &LIMITS);
        assert_eq!(words(&outcome), ("done", ""));
        assert_eq!(fs::read(model.file_path(&models)).unwrap(), CONTENT);
        assert_eq!(native::installed(&model, &models), Installed::Verified);
        assert_eq!(names(&model, &models), ["tiny.gguf", "verified"], "no .partial and no temporary record is left");
        let said = String::from_utf8(out).unwrap();
        assert!(said.contains("tiny: installed and verified"), "{said}");
        assert!(said.contains("a snapshot of STATE and DATA needs"), "{said}");
        assert!(!said.contains("WARNING"), "{said}");

        // The same file again: nothing to do, and the source is not read.
        let outcome = import_with(&roots, &model, Part::Model, &b"anything"[..], &mut Vec::new(), &LIMITS);
        assert_eq!(words(&outcome), ("nothing", "tiny is installed and verified; nothing to do"));
        fs::remove_dir_all(&roots.parent).unwrap();
    }

    #[test]
    fn a_short_a_long_and_a_wrong_file_are_refused_and_nothing_of_them_is_kept() {
        let roots = temp_roots("model-refused");
        let model = tiny("tiny", CONTENT);
        let models = models_dir(&roots);
        let mut wrong = CONTENT.to_vec();
        wrong[7] ^= 1;
        let mut long = CONTENT.to_vec();
        long.push(b'!');
        for (what, source, part) in [
            ("short", &CONTENT[..CONTENT.len() - 1], "the file ended after 56 of 57 bytes"),
            ("empty", &CONTENT[..0], "the file ended after 0 of 57 bytes"),
            ("long", &long[..], "the file runs past 57 bytes, the size of tiny.gguf"),
            ("wrong", &wrong[..], "has the size of tiny.gguf and its sha256 is"),
        ] {
            // What a download left before is gone as well: the import replaced it.
            fs::create_dir_all(model.dir(&models)).unwrap();
            fs::write(model.partial_path(&models), b"an earlier download").unwrap();
            let outcome = import_with(&roots, &model, Part::Model, source, &mut Vec::new(), &LIMITS);
            let (kind, reason) = words(&outcome);
            assert_eq!(kind, "refused", "{what}: {reason}");
            assert!(reason.contains(part) && reason.contains("nothing of it is kept"), "{what}: {reason}");
            assert_eq!(names(&model, &models), Vec::<String>::new(), "{what}");
            assert_eq!(native::installed(&model, &models), Installed::No, "{what}");
        }
        fs::remove_dir_all(&roots.parent).unwrap();
    }

    /// A source that fails after its first bytes.
    struct Cut(usize);
    impl Read for Cut {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if self.0 == 0 {
                return Err(io::Error::new(io::ErrorKind::ConnectionReset, "the upload was cut"));
            }
            let n = self.0.min(buf.len()).min(CONTENT.len());
            buf[..n].copy_from_slice(&CONTENT[..n]);
            self.0 -= n;
            Ok(n)
        }
    }

    #[test]
    fn a_source_that_fails_is_a_failure_and_nothing_is_kept() {
        let roots = temp_roots("model-cut");
        let model = tiny("tiny", CONTENT);
        let outcome = import_with(&roots, &model, Part::Model, Cut(10), &mut Vec::new(), &LIMITS);
        let (kind, reason) = words(&outcome);
        assert_eq!(kind, "failed");
        assert!(reason.contains("failed after 10 bytes") && reason.contains("the upload was cut"), "{reason}");
        assert_eq!(names(&model, &models_dir(&roots)), Vec::<String>::new());
        fs::remove_dir_all(&roots.parent).unwrap();
    }

    #[test]
    fn the_reserve_of_data_stays_free_before_and_during_an_import() {
        let roots = temp_roots("model-reserve");
        let model = tiny("tiny", CONTENT);
        let models = models_dir(&roots);
        // Before: the file and the reserve do not both fit.
        let tight = |_: &Path| Ok(RESERVE_BYTES + 56);
        let outcome = import_with(&roots, &model, Part::Model, CONTENT, &mut Vec::new(), &Limits { check_every: 8, free: &tight });
        let (kind, reason) = words(&outcome);
        assert_eq!(kind, "refused");
        assert_eq!(reason, "refused: DATA has 256 MB free; Tiny needs 0 MB plus a reserve of 256 MB");
        assert_eq!(names(&model, &models), Vec::<String>::new());
        // One byte more and it fits.
        let fits = |_: &Path| Ok(RESERVE_BYTES + 57);
        assert_eq!(words(&import_with(&roots, &model, Part::Model, CONTENT, &mut Vec::new(), &Limits { check_every: 8, free: &fits })).0, "done");
        fs::remove_dir_all(model.dir(&models)).unwrap();

        // During: something else fills DATA while the file is written.
        let calls = std::cell::Cell::new(0u32);
        let filling = |_: &Path| {
            calls.set(calls.get() + 1);
            Ok(if calls.get() == 1 { RESERVE_BYTES + 1_000 } else { RESERVE_BYTES - 1 })
        };
        let outcome = import_with(&roots, &model, Part::Model, CONTENT, &mut Vec::new(), &Limits { check_every: 8, free: &filling });
        let (kind, reason) = words(&outcome);
        assert_eq!(kind, "refused");
        assert!(reason.contains("DATA is down to 255 MB free and its reserve of 256 MB stays"), "{reason}");
        assert_eq!(names(&model, &models), Vec::<String>::new());
        assert_eq!(calls.get(), 2, "asked once before and once while writing");
        fs::remove_dir_all(&roots.parent).unwrap();
    }

    #[test]
    fn a_model_that_fills_data_is_installed_with_a_warning_about_the_next_snapshot() {
        let roots = temp_roots("model-warning");
        populate(&roots);
        let model = tiny("tiny", CONTENT);
        // Room for the file and the reserve when asked before, the reserve alone after.
        let calls = std::cell::Cell::new(0u32);
        let free = |_: &Path| {
            calls.set(calls.get() + 1);
            Ok(if calls.get() == 1 { RESERVE_BYTES + 1_000 } else { RESERVE_BYTES })
        };
        let mut out = Vec::new();
        let outcome = import_with(&roots, &model, Part::Model, CONTENT, &mut out, &Limits { check_every: 1 << 20, free: &free });
        assert_eq!(words(&outcome).0, "done");
        let said = String::from_utf8(out).unwrap();
        assert!(said.contains("WARNING: the snapshot an update takes before a new release first runs would be refused"), "{said}");
        fs::remove_dir_all(&roots.parent).unwrap();
    }

    #[test]
    fn a_check_gives_the_catalogues_file_its_record_and_removes_any_other() {
        let roots = temp_roots("model-verify");
        let model = tiny("tiny", CONTENT);
        let models = models_dir(&roots);
        let (kind, reason) = {
            let outcome = verify_command(&roots, &model, &mut Vec::new());
            (words(&outcome).0, words(&outcome).1.to_string())
        };
        assert_eq!((kind, reason.as_str()), ("refused", "refused: tiny is not installed"));

        // The right bytes that nobody vouched for: a crash after the rename, a copy by hand.
        fs::create_dir_all(model.dir(&models)).unwrap();
        fs::write(model.file_path(&models), CONTENT).unwrap();
        assert!(matches!(native::installed(&model, &models), Installed::Unverified(_)));
        let mut out = Vec::new();
        assert_eq!(words(&verify_command(&roots, &model, &mut out)).0, "done");
        assert_eq!(native::installed(&model, &models), Installed::Verified);
        assert!(String::from_utf8(out).unwrap().contains("tiny: verified"));

        // The same size, other bytes.
        let mut wrong = CONTENT.to_vec();
        wrong[0] ^= 0x20;
        fs::write(model.file_path(&models), &wrong).unwrap();
        let outcome = verify_command(&roots, &model, &mut Vec::new());
        let (kind, reason) = words(&outcome);
        assert_eq!(kind, "failed");
        assert!(reason.starts_with("the sha256 of tiny.gguf is ") && reason.ends_with("it is not this release's file of Tiny and was removed. Install tiny again"), "{reason}");
        assert_eq!(names(&model, &models), Vec::<String>::new(), "the file and its record are gone");

        // Another size: no need to read it.
        fs::write(model.file_path(&models), &CONTENT[..10]).unwrap();
        let outcome = verify_command(&roots, &model, &mut Vec::new());
        let (kind, reason) = words(&outcome);
        assert_eq!(kind, "failed");
        assert!(reason.starts_with("tiny.gguf is 10 bytes and the catalogue's file is 57"), "{reason}");
        assert_eq!(names(&model, &models), Vec::<String>::new());
        fs::remove_dir_all(&roots.parent).unwrap();
    }

    #[test]
    fn a_removal_takes_the_directory_and_spares_the_model_kept_loaded() {
        let roots = temp_roots("model-remove");
        // The settings name a catalogue model, so the test removes that one's directory.
        let model = &native::CATALOGUE[0];
        let models = models_dir(&roots);
        let outcome = remove_command(&roots, model, &mut Vec::new());
        assert_eq!(words(&outcome), ("nothing", "qwen3.8-27b is not installed; nothing to do"));

        fs::create_dir_all(model.dir(&models)).unwrap();
        fs::write(model.partial_path(&models), vec![0u8; 3 * 1024 * 1024]).unwrap();
        native::write_settings(&settings_path(&roots), Some(&native::Wanted::new(model))).unwrap();
        let outcome = remove_command(&roots, model, &mut Vec::new());
        assert_eq!(words(&outcome), ("refused", "refused: the settings ask for qwen3.8-27b to be kept loaded; free it first (/native off)"));
        assert!(model.partial_path(&models).exists());

        // Another model kept loaded, or none: this one goes.
        native::write_settings(&settings_path(&roots), Some(&native::Wanted::new(&native::CATALOGUE[1]))).unwrap();
        let mut out = Vec::new();
        assert_eq!(words(&remove_command(&roots, model, &mut out)).0, "done");
        assert_eq!(String::from_utf8(out).unwrap(), "qwen3.8-27b: removed, 3 MB freed\n");
        assert!(!model.dir(&models).exists());
        fs::remove_dir_all(&roots.parent).unwrap();
    }

    /// What a release whose catalogue had other models left under the
    /// models' directory is listed after the catalogue, by its directory's
    /// name and its size, and removed by that name under the job's lock. A
    /// model of the catalogue, a link and a name that is not there are no
    /// such directory, and nothing of theirs is touched.
    #[test]
    fn the_files_of_a_model_the_catalogue_does_not_have_are_listed_and_removed_by_name() {
        let roots = temp_roots("model-others");
        let models = models_dir(&roots);
        let gone = models.join("qwen3.5-4b");
        fs::create_dir_all(&gone).unwrap();
        fs::write(gone.join("Qwen3.5-4B-Q4_K_M.gguf"), vec![0u8; 2 * 1024 * 1024]).unwrap();
        fs::write(gone.join("verified"), b"file=Qwen3.5-4B-Q4_K_M.gguf\n").unwrap();
        let kept = &native::CATALOGUE[0];
        fs::create_dir_all(kept.dir(&models)).unwrap();
        fs::write(kept.partial_path(&models), b"some of it").unwrap();
        std::os::unix::fs::symlink(kept.dir(&models), models.join("qwen3.5-9b")).unwrap();

        let mut out = Vec::new();
        assert_eq!(words(&list_command(&roots, &mut out)).0, "done");
        let said = String::from_utf8(out).unwrap();
        let lines: Vec<&str> = said.lines().collect();
        assert_eq!(lines.len(), native::CATALOGUE.len() + 2, "{said}");
        assert_eq!(lines[native::CATALOGUE.len()], "qwen3.5-4b  not a model of this release's catalogue: its files, 2 MB, are removed with /native remove qwen3.5-4b");
        assert!(lines[native::CATALOGUE.len() + 1].starts_with("DATA has "), "{said}");

        for name in [kept.id, "qwen3.5-9b", "qwen3.8-9b"] {
            let outcome = remove_other_command(&roots, name, &mut Vec::new());
            let nothing = format!("{name}: no directory of that name is under the models' directory; nothing to do");
            assert_eq!(words(&outcome), ("nothing", nothing.as_str()));
        }
        assert!(kept.partial_path(&models).exists() && models.join("qwen3.5-9b").symlink_metadata().is_ok());

        let held = job_lock(&models).expect("the lock is free");
        let refused = remove_other_command(&roots, "qwen3.5-4b", &mut Vec::new());
        let (kind, reason) = words(&refused);
        assert_eq!(kind, "refused");
        assert!(reason.contains("another model job is running"), "{reason}");
        assert!(gone.exists());
        drop(held);

        let mut out = Vec::new();
        assert_eq!(words(&remove_other_command(&roots, "qwen3.5-4b", &mut out)).0, "done");
        assert_eq!(String::from_utf8(out).unwrap(), "qwen3.5-4b: removed, 2 MB freed\n");
        assert!(!gone.exists() && kept.partial_path(&models).exists(), "the catalogue's model is as it was");
        let mut out = Vec::new();
        list_command(&roots, &mut out);
        assert_eq!(String::from_utf8(out).unwrap().lines().count(), native::CATALOGUE.len() + 1);
        fs::remove_dir_all(&roots.parent).unwrap();
    }

    #[test]
    fn a_second_job_is_refused_while_one_runs() {
        let roots = temp_roots("model-lock");
        let model = tiny("tiny", CONTENT);
        let models = models_dir(&roots);
        let held = job_lock(&models).expect("the first job takes the lock");
        for outcome in [
            import_with(&roots, &model, Part::Model, CONTENT, &mut Vec::new(), &LIMITS),
            verify_command(&roots, &model, &mut Vec::new()),
            remove_command(&roots, &model, &mut Vec::new()),
        ] {
            let (kind, reason) = words(&outcome);
            assert_eq!(kind, "refused");
            assert!(reason.contains("another model job is running"), "{reason}");
        }
        assert_eq!(names(&model, &models), Vec::<String>::new(), "the refused import wrote nothing");
        assert!(native::job_running(&models), "a reader sees the job");
        drop(held);
        assert!(!native::job_running(&models));
        assert_eq!(words(&import_with(&roots, &model, Part::Model, CONTENT, &mut Vec::new(), &LIMITS)).0, "done");
        fs::remove_dir_all(&roots.parent).unwrap();
    }

    #[test]
    fn the_listing_says_how_each_model_stands() {
        let roots = temp_roots("model-list");
        let models = models_dir(&roots);
        let first = &native::CATALOGUE[0];
        fs::create_dir_all(first.dir(&models)).unwrap();
        fs::write(first.partial_path(&models), vec![0u8; 5 * 1024 * 1024]).unwrap();
        let second = &native::CATALOGUE[1];
        fs::create_dir_all(second.dir(&models)).unwrap();
        fs::write(second.file_path(&models), b"not the file").unwrap();
        let mut out = Vec::new();
        assert_eq!(words(&list_command(&roots, &mut out)).0, "done");
        let said = String::from_utf8(out).unwrap();
        let lines: Vec<&str> = said.lines().collect();
        assert_eq!(lines[0], "qwen3.8-27b  Qwen3.8 27B (Q4_K_M, 16217 MB and 884 MB for images, Apache-2.0): incomplete, 5 of 16217 MB are there");
        assert_eq!(
            lines[1],
            "qwen3.8-27b-bf16  Qwen3.8 27B BF16 (BF16, 52125 MB and 888 MB for images, Apache-2.0): installed, not usable: the file was never checked (installing the model again checks it, and replaces a file that is not this release's)"
        );
        assert_eq!(
            lines[2],
            "inkling-2-mini  Inkling 2 Mini (Q4_K_M, 16668 MB and 609 MB for images, Apache-2.0, with its maker's Model Acceptable Use Policy): not installed; its terms are not accepted here (/native terms inkling-2-mini)"
        );
        assert_eq!(lines[3], "qwen4-35b-a3b  Qwen4 35B-A3B (Q4_K_M, 34406 MB and 857 MB for images, Apache-2.0): not installed");
        assert_eq!(lines[4], "bonsai-2.5-27b  Ternary Bonsai 2.5 27B (Q2_0, 7545 MB and 600 MB for images, Apache-2.0): not installed");
        assert_eq!(
            lines[5],
            "muse-glimmer-1.5-30b  Muse Glimmer 1.5 30B (Q4_K, 14959 MB and 1587 MB for images, Apache-2.0, with its maker's Muse Glimmer Usage Policy): not installed; its terms are not accepted here (/native terms muse-glimmer-1.5-30b)"
        );
        assert_eq!(
            lines[6],
            "muse-glimmer-1.5-30b-bf16  Muse Glimmer 1.5 30B BF16 (BF16, 53143 MB and 3674 MB for images, Apache-2.0, with its maker's Muse Glimmer Usage Policy): not installed; its terms are not accepted here (/native terms muse-glimmer-1.5-30b-bf16)"
        );
        assert!(lines[7].starts_with("DATA has ") && lines[7].ends_with(" MB free"), "{said}");
        assert_eq!(lines.len(), 8);
        // Accepted: the line says how the files stand and nothing of the terms.
        let inkling = native::by_id("inkling-2-mini").unwrap();
        native::accept_terms(inkling, &terms_dir(&roots), 1_764_183_000, "console").unwrap().unwrap();
        let mut out = Vec::new();
        assert_eq!(words(&list_command(&roots, &mut out)).0, "done");
        let said = String::from_utf8(out).unwrap();
        assert_eq!(
            said.lines().nth(2).unwrap(),
            "inkling-2-mini  Inkling 2 Mini (Q4_K_M, 16668 MB and 609 MB for images, Apache-2.0, with its maker's Model Acceptable Use Policy): not installed"
        );
        assert_eq!(state_words(Target::of(&tiny("tiny", CONTENT), Part::Model), &models), "not installed");
        fs::remove_dir_all(&roots.parent).unwrap();
    }

    #[test]
    fn progress_is_a_line_every_five_percent_and_none_at_the_end() {
        let model = NativeModel { bytes: 1_000, ..tiny("tiny", CONTENT) };
        let mut progress = Progress::new(Target::of(&model, Part::Model), "read", 0);
        let mut out = Vec::new();
        for done in [10, 49, 50, 51, 99, 100, 149, 400, 999, 1_000] {
            progress.at(done, &mut out);
        }
        let said = String::from_utf8(out).unwrap();
        let percents: Vec<&str> = said.lines().map(|l| l.rsplit_once('(').unwrap().1).collect();
        assert_eq!(percents, ["5%)", "10%)", "40%)", "99%)"], "{said}");
        assert!(said.starts_with("tiny: read 0 of 0 MB (5%)\n"), "{said}");
        // A resumed copy starts counting from what is there.
        let mut resumed = Progress::new(Target::of(&model, Part::Model), "read", 620);
        let mut out = Vec::new();
        for done in [630, 649, 650] {
            resumed.at(done, &mut out);
        }
        assert_eq!(String::from_utf8(out).unwrap().lines().count(), 1);
    }

    use crate::fetch::test_support::{Answer, range_start, serve, step};

    /// A file a connection can be cut in the middle of: 800,000 bytes.
    fn file() -> Vec<u8> {
        (0..200_000u32).flat_map(u32::to_le_bytes).collect()
    }

    /// The rest of `content` from a byte on, as a server that takes ranges
    /// answers.
    fn part(content: &[u8], from: usize) -> Answer {
        Answer::new("HTTP/1.1 206 Partial Content", &content[from..])
            .header(format!("content-range: bytes {from}-{}/{}", content.len() - 1, content.len()))
    }

    /// The byte each request asked from, in the order the requests came.
    fn asked(heads: &std::sync::mpsc::Receiver<String>) -> Vec<Option<u64>> {
        heads.try_iter().map(|head| range_start(&head)).collect()
    }

    /// Nothing listens here: a request to it fails the test that made it.
    const NOBODY: &str = "http://127.0.0.1:1/unused";

    #[test]
    fn a_download_is_installed_with_its_record_after_one_request() {
        let roots = temp_roots("model-download");
        let content = file();
        let model = tiny("tiny", &content);
        let models = models_dir(&roots);
        let whole = content.clone();
        let (url, heads) = serve(vec![step(move |_| Answer::new("HTTP/1.1 200 OK", &whole))]);
        let mut out = Vec::new();
        assert_eq!(words(&install_with(&roots, &model, &url, &mut out, &LIMITS)), ("done", ""));
        assert_eq!(fs::read(model.file_path(&models)).unwrap(), content);
        assert_eq!(native::installed(&model, &models), Installed::Verified);
        assert_eq!(names(&model, &models), ["tiny.gguf", "verified"]);
        assert_eq!(asked(&heads), [None], "one request, for the whole");
        let said = String::from_utf8(out).unwrap();
        assert!(said.contains(&format!("tiny: downloading tiny.gguf (0 MB) from {url}")), "{said}");
        assert!(said.contains("tiny: installed and verified"), "{said}");
        // Again: nothing to do, and nobody is asked.
        assert_eq!(
            words(&install_with(&roots, &model, NOBODY, &mut Vec::new(), &LIMITS)),
            ("nothing", "tiny is installed and verified; nothing to do")
        );
        fs::remove_dir_all(&roots.parent).unwrap();
    }

    #[test]
    fn a_connection_that_ends_early_is_followed_by_a_request_for_the_rest() {
        let roots = temp_roots("model-resume");
        let content = file();
        let model = tiny("tiny", &content);
        let (first, second, third) = (content.clone(), content.clone(), content.clone());
        let (url, heads) = serve(vec![
            // The length promised, and the connection closed short of it.
            step(move |_| Answer::new("HTTP/1.1 200 OK", &first).cut_after(300_000)),
            // No length promised, and the body simply ends.
            step(move |head| part(&second, range_start(head).unwrap() as usize).without_length().cut_after(200_000)),
            step(move |head| part(&third, range_start(head).unwrap() as usize)),
        ]);
        let mut out = Vec::new();
        let outcome = install_with(&roots, &model, &url, &mut out, &LIMITS);
        let said = String::from_utf8(out).unwrap();
        assert_eq!(words(&outcome), ("done", ""), "{said}");
        assert_eq!(asked(&heads), [None, Some(300_000), Some(500_000)]);
        assert_eq!(fs::read(model.file_path(&models_dir(&roots))).unwrap(), content);
        assert_eq!(said.matches("asking for the rest").count(), 2, "{said}");
        assert!(said.contains("tiny: the connection ended after 0 of 0 MB; asking for the rest"), "{said}");
        fs::remove_dir_all(&roots.parent).unwrap();
    }

    /// A request for the rest that fails says as much of what arrived as a
    /// download that stopped does: it is kept, and the next install asks for
    /// the rest of it.
    #[test]
    fn a_request_for_the_rest_that_fails_says_that_what_arrived_is_kept() {
        let roots = temp_roots("model-rest-refused");
        let content = file();
        let model = tiny("tiny", &content);
        let first = content.clone();
        let (url, _heads) = serve(vec![
            step(move |_| Answer::new("HTTP/1.1 200 OK", &first).cut_after(300_000)),
            step(|_| Answer::new("HTTP/1.1 503 Service Unavailable", b"")),
        ]);
        let outcome = install_with(&roots, &model, &url, &mut Vec::new(), &LIMITS);
        let (kind, said) = words(&outcome);
        assert_eq!(kind, "failed");
        assert!(said.starts_with("the download stopped after 300000 of 800000 bytes: ") && said.contains("HTTP 503"), "{said}");
        assert!(said.ends_with("What arrived is kept, and installing again asks for the rest"), "{said}");
        assert_eq!(fs::read(model.partial_path(&models_dir(&roots))).unwrap(), &content[..300_000]);
        let rest = content.clone();
        let (url, heads) = serve(vec![step(move |head| part(&rest, range_start(head).unwrap() as usize))]);
        assert_eq!(words(&install_with(&roots, &model, &url, &mut Vec::new(), &LIMITS)), ("done", ""));
        assert_eq!(asked(&heads), [Some(300_000)]);
        assert_eq!(fs::read(model.file_path(&models_dir(&roots))).unwrap(), content);
        // Nothing arrived: the failure alone.
        let (url, _heads) = serve(vec![step(|_| Answer::new("HTTP/1.1 503 Service Unavailable", b""))]);
        let none = temp_roots("model-none-came");
        let outcome = install_with(&none, &model, &url, &mut Vec::new(), &LIMITS);
        assert!(words(&outcome).1.starts_with("GET ") && !words(&outcome).1.contains("kept"), "{outcome:?}");
        for roots in [roots, none] {
            fs::remove_dir_all(&roots.parent).unwrap();
        }
    }

    #[test]
    fn what_an_earlier_download_left_is_hashed_again_and_the_rest_asked_for() {
        let roots = temp_roots("model-partial");
        let content = file();
        let model = tiny("tiny", &content);
        let models = models_dir(&roots);
        let start_with = |left: &[u8]| {
            let _ = fs::remove_dir_all(model.dir(&models));
            fs::create_dir_all(model.dir(&models)).unwrap();
            fs::write(model.partial_path(&models), left).unwrap();
        };
        let the_rest = || {
            let rest = content.clone();
            serve(vec![step(move |head| part(&rest, range_start(head).unwrap() as usize))])
        };

        start_with(&content[..123_456]);
        let (url, heads) = the_rest();
        let mut out = Vec::new();
        assert_eq!(words(&install_with(&roots, &model, &url, &mut out, &LIMITS)), ("done", ""));
        assert_eq!(asked(&heads), [Some(123_456)]);
        assert_eq!(native::installed(&model, &models), Installed::Verified);
        assert!(String::from_utf8(out).unwrap().contains("tiny: 0 of 0 MB are there from an earlier download; checking them"));

        // Bytes that were not the file's: the whole hashes wrong and nothing is kept.
        let mut left = content[..123_456].to_vec();
        left[1_000] ^= 0xff;
        start_with(&left);
        let (url, _heads) = the_rest();
        let outcome = install_with(&roots, &model, &url, &mut Vec::new(), &LIMITS);
        let (kind, reason) = words(&outcome);
        assert_eq!(kind, "failed");
        assert!(reason.starts_with("the download has the size of tiny.gguf and its sha256 is "), "{reason}");
        assert!(reason.ends_with("nothing of it is kept. Install tiny again"), "{reason}");
        assert_eq!(names(&model, &models), Vec::<String>::new());

        // All of it is there (a run that ended between the last byte and the rename): nobody is asked.
        start_with(&content);
        assert_eq!(words(&install_with(&roots, &model, NOBODY, &mut Vec::new(), &LIMITS)), ("done", ""));
        assert_eq!(native::installed(&model, &models), Installed::Verified);

        // More than the file is no start of it: the whole is asked for.
        let mut more = content.clone();
        more.extend_from_slice(b"and more");
        start_with(&more);
        let whole = content.clone();
        let (url, heads) = serve(vec![step(move |_| Answer::new("HTTP/1.1 200 OK", &whole))]);
        assert_eq!(words(&install_with(&roots, &model, &url, &mut Vec::new(), &LIMITS)), ("done", ""));
        assert_eq!(asked(&heads), [None]);
        assert_eq!(fs::read(model.file_path(&models)).unwrap(), content);
        fs::remove_dir_all(&roots.parent).unwrap();
    }

    #[test]
    fn a_source_that_takes_no_range_sends_the_file_again_once() {
        let roots = temp_roots("model-noranges");
        let content = file();
        let model = tiny("tiny", &content);
        let models = models_dir(&roots);
        fs::create_dir_all(model.dir(&models)).unwrap();
        fs::write(model.partial_path(&models), &content[..100_000]).unwrap();
        let whole = content.clone();
        let (url, heads) = serve(vec![step(move |_| Answer::new("HTTP/1.1 200 OK", &whole))]);
        let mut out = Vec::new();
        assert_eq!(words(&install_with(&roots, &model, &url, &mut out, &LIMITS)), ("done", ""));
        assert_eq!(asked(&heads), [Some(100_000)], "the rest was asked for");
        assert_eq!(fs::read(model.file_path(&models)).unwrap(), content, "the whole came, and was written from the first byte");
        assert!(String::from_utf8(out).unwrap().contains("tiny: the source takes no ranges; the file comes again from its first byte"));

        // Cut on such a source: a further request would bring the whole a third time.
        fs::remove_dir_all(model.dir(&models)).unwrap();
        fs::create_dir_all(model.dir(&models)).unwrap();
        fs::write(model.partial_path(&models), &content[..100_000]).unwrap();
        let (first, second) = (content.clone(), content.clone());
        let (url, heads) = serve(vec![
            step(move |_| Answer::new("HTTP/1.1 200 OK", &first).cut_after(50_000)),
            step(move |_| Answer::new("HTTP/1.1 200 OK", &second)),
        ]);
        let outcome = install_with(&roots, &model, &url, &mut Vec::new(), &LIMITS);
        assert_eq!(
            words(&outcome),
            ("failed", "the source takes no ranges and the download stopped again, after 50000 of 800000 bytes; what arrived is kept")
        );
        assert_eq!(asked(&heads), [Some(100_000), Some(50_000)]);
        assert_eq!(fs::read(model.partial_path(&models)).unwrap(), &content[..50_000]);
        fs::remove_dir_all(&roots.parent).unwrap();
    }

    #[test]
    fn a_file_of_another_size_at_the_source_is_refused_before_a_byte_is_written() {
        let roots = temp_roots("model-size");
        let content = file();
        let model = tiny("tiny", &content);
        let models = models_dir(&roots);
        let other = content.clone();
        let (url, _heads) = serve(vec![step(move |_| Answer::new("HTTP/1.1 200 OK", &other).declaring(800_001))]);
        let outcome = install_with(&roots, &model, &url, &mut Vec::new(), &LIMITS);
        let another_size = "the source's file is 800001 bytes and the catalogue's tiny.gguf is 800000; nothing was downloaded";
        assert_eq!(words(&outcome), ("failed", another_size));
        assert_eq!(names(&model, &models), Vec::<String>::new(), "no empty .partial is left");

        // The same on a resume: what was there stays as it was.
        fs::write(model.partial_path(&models), &content[..1_000]).unwrap();
        let (url, _heads) = serve(vec![step(|_| {
            Answer::new("HTTP/1.1 206 Partial Content", b"x").header("content-range: bytes 1000-800000/800001".into())
        })]);
        let outcome = install_with(&roots, &model, &url, &mut Vec::new(), &LIMITS);
        assert_eq!(words(&outcome), ("failed", another_size));
        assert_eq!(fs::read(model.partial_path(&models)).unwrap(), &content[..1_000]);
        fs::remove_dir_all(&roots.parent).unwrap();
    }

    #[test]
    fn a_request_that_brings_no_byte_ends_the_job_and_twenty_requests_are_the_most() {
        let roots = temp_roots("model-nothing");
        let content = file();
        let model = tiny("tiny", &content);
        let models = models_dir(&roots);
        let whole = content.clone();
        let (url, heads) = serve(vec![step(move |_| Answer::new("HTTP/1.1 200 OK", &whole).cut_after(0))]);
        let outcome = install_with(&roots, &model, &url, &mut Vec::new(), &LIMITS);
        let (kind, reason) = words(&outcome);
        assert_eq!(kind, "failed");
        assert!(reason.starts_with("the download stopped before any of its 800000 bytes came: the connection failed ("), "{reason}");
        assert!(reason.ends_with(')'), "nothing came, and nothing is said to be kept: {reason}");
        assert!(!reason.contains("http"), "the reason names no address: {reason}");
        assert_eq!(asked(&heads), [None], "no second request after one that brought nothing");
        assert_eq!(names(&model, &models), Vec::<String>::new(), "an empty .partial is no download");

        let (url, _heads) = serve(vec![step(|_| Answer::new("HTTP/1.1 404 Not Found", b"no such file"))]);
        let outcome = install_with(&roots, &model, &url, &mut Vec::new(), &LIMITS);
        assert_eq!(words(&outcome), ("failed", format!("GET {url} → HTTP 404: Not Found").as_str()));
        assert_eq!(names(&model, &models), Vec::<String>::new());

        let outcome = install_with(&roots, &model, NOBODY, &mut Vec::new(), &LIMITS);
        let (kind, reason) = words(&outcome);
        assert_eq!(kind, "failed");
        assert!(reason.starts_with(&format!("GET {NOBODY}: ")), "{reason}");
        assert_eq!(reason.matches("http").count(), 1, "the address as it was given, once: {reason}");

        // A byte a request, each asking for the rest: the twentieth request is the last.
        let mut script = Vec::new();
        for _ in 0..REQUESTS_MAX {
            let rest = content.clone();
            script.push(step(move |head| match range_start(head) {
                None => Answer::new("HTTP/1.1 200 OK", &rest).cut_after(1),
                Some(from) => part(&rest, from as usize).cut_after(1),
            }));
        }
        let (url, heads) = serve(script);
        let outcome = install_with(&roots, &model, &url, &mut Vec::new(), &LIMITS);
        let (kind, reason) = words(&outcome);
        assert_eq!(kind, "failed");
        assert!(reason.starts_with("the download stopped after 20 of 800000 bytes"), "{reason}");
        assert_eq!(asked(&heads), (0..20).map(|n| (n > 0).then_some(n)).collect::<Vec<_>>());
        assert_eq!(fs::read(model.partial_path(&models)).unwrap(), &content[..20], "what arrived is kept");
        fs::remove_dir_all(&roots.parent).unwrap();
    }

    #[test]
    fn a_file_that_is_there_is_checked_before_anybody_is_asked() {
        let roots = temp_roots("model-there");
        let content = file();
        let model = tiny("tiny", &content);
        let models = models_dir(&roots);
        fs::create_dir_all(model.dir(&models)).unwrap();
        fs::write(model.file_path(&models), &content).unwrap();
        // The catalogue's bytes without a record: verified, and no request.
        let mut out = Vec::new();
        assert_eq!(words(&install_with(&roots, &model, NOBODY, &mut out, &LIMITS)), ("done", ""));
        assert_eq!(native::installed(&model, &models), Installed::Verified);
        let said = String::from_utf8(out).unwrap();
        assert!(said.contains("tiny: a file is there (the file was never checked)"), "{said}");
        assert!(said.contains("tiny: it is the catalogue's file; verified"), "{said}");

        // Other bytes under the file's name, and no record: removed, then downloaded.
        let mut wrong = content.clone();
        wrong[5] ^= 1;
        fs::write(model.file_path(&models), &wrong).unwrap();
        fs::remove_file(model.verified_path(&models)).unwrap();
        let whole = content.clone();
        let (url, heads) = serve(vec![step(move |_| Answer::new("HTTP/1.1 200 OK", &whole))]);
        let mut out = Vec::new();
        assert_eq!(words(&install_with(&roots, &model, &url, &mut out, &LIMITS)), ("done", ""));
        assert_eq!(asked(&heads), [None]);
        assert_eq!(fs::read(model.file_path(&models)).unwrap(), content);
        assert_eq!(native::installed(&model, &models), Installed::Verified);
        assert!(String::from_utf8(out).unwrap().contains("it is not this release's file of Tiny and was removed"));
        fs::remove_dir_all(&roots.parent).unwrap();
    }

    #[test]
    fn the_reserve_stops_a_download_and_what_arrived_is_kept() {
        let roots = temp_roots("model-download-reserve");
        let content = file();
        let model = tiny("tiny", &content);
        let models = models_dir(&roots);
        // Before: the file and the reserve do not both fit, and nobody is asked.
        let tight = |_: &Path| Ok(RESERVE_BYTES + 799_999);
        let outcome = install_with(&roots, &model, NOBODY, &mut Vec::new(), &Limits { check_every: 8, free: &tight });
        assert_eq!(words(&outcome), ("refused", "refused: DATA has 256 MB free; Tiny needs 0 MB plus a reserve of 256 MB"));
        assert_eq!(names(&model, &models), Vec::<String>::new());
        // With a part there, the rest is what has to fit.
        fs::write(model.partial_path(&models), &content[..700_000]).unwrap();
        let rest_does_not_fit = |_: &Path| Ok(RESERVE_BYTES + 99_999);
        let outcome = install_with(&roots, &model, NOBODY, &mut Vec::new(), &Limits { check_every: 8, free: &rest_does_not_fit });
        assert_eq!(words(&outcome), ("refused", "refused: DATA has 256 MB free; the rest of Tiny needs 0 MB plus a reserve of 256 MB"));
        assert_eq!(fs::metadata(model.partial_path(&models)).unwrap().len(), 700_000, "what was there stays");

        // During: DATA fills while the rest arrives.
        let calls = std::cell::Cell::new(0u32);
        let filling = |_: &Path| {
            calls.set(calls.get() + 1);
            Ok(if calls.get() == 1 { RESERVE_BYTES + 1_000_000 } else { RESERVE_BYTES - 1 })
        };
        let rest = content.clone();
        let (url, _heads) = serve(vec![step(move |head| part(&rest, range_start(head).unwrap() as usize))]);
        let outcome = install_with(&roots, &model, &url, &mut Vec::new(), &Limits { check_every: 8, free: &filling });
        let (kind, reason) = words(&outcome);
        assert_eq!(kind, "refused");
        assert_eq!(reason, "refused: DATA is down to 255 MB free and its reserve of 256 MB stays; what arrived is kept (/native remove frees it)");
        let kept = fs::read(model.partial_path(&models)).unwrap();
        assert!(kept.len() > 700_000 && kept == content[..kept.len()], "{}", kept.len());
        fs::remove_dir_all(&roots.parent).unwrap();
    }

    /// The models are DATA's, and no backup is: a snapshot holds none of
    /// them, and a restore leaves them as they are. `snapshot` names the two
    /// directories of DATA it archives and replaces; this pins that the
    /// models' directory is neither.
    /// Which file each request of a script asked for, in the order they came.
    fn paths(heads: &std::sync::mpsc::Receiver<String>) -> Vec<String> {
        heads.try_iter().map(|head| head.split_whitespace().nth(1).unwrap_or_default().to_string()).collect()
    }

    /// Where an install finds each of a stand-in model's files on a script's
    /// server.
    fn both(url: &str) -> impl Fn(Part) -> String + '_ {
        move |part| match part {
            Part::Model => url.to_string(),
            Part::Images => url.replace("model.gguf", "images.gguf"),
        }
    }

    /// An install brings a model's two files, the model file first, each
    /// with a record of its own. A second install asks nobody.
    #[test]
    fn a_model_is_installed_with_its_image_file_the_model_file_first() {
        let roots = temp_roots("model-both");
        populate(&roots);
        let content = file();
        let model = tiny("tiny", &content);
        let models = models_dir(&roots);
        let whole = content.clone();
        let (url, heads) = serve(vec![
            step(move |_| Answer::new("HTTP/1.1 200 OK", &whole)),
            step(|_| Answer::new("HTTP/1.1 200 OK", IMAGES)),
        ]);
        let mut out = Vec::new();
        assert_eq!(words(&install_from(&roots, &model, &both(&url), &mut out, &LIMITS)), ("done", ""));
        assert_eq!(paths(&heads), ["/model.gguf", "/images.gguf"]);
        assert_eq!(fs::read(model.file_path(&models)).unwrap(), content);
        assert_eq!(fs::read(model.path_of(Part::Images, &models)).unwrap(), IMAGES);
        assert_eq!(
            (native::installed(&model, &models), native::installed_part(&model, Part::Images, &models)),
            (Installed::Verified, Installed::Verified)
        );
        assert_eq!(names(&model, &models), ["tiny-images.gguf", "tiny.gguf", "verified", "verified-images"]);
        let said = String::from_utf8(out).unwrap();
        let lines: Vec<&str> = said.lines().collect();
        let at = |needle: &str| lines.iter().position(|line| line.contains(needle)).unwrap_or_else(|| panic!("{needle}: {said}"));
        assert!(at("tiny: installed and verified") < at("tiny image file: downloading tiny-images.gguf (0 MB) from "), "{said}");
        assert!(at("tiny image file: downloading") < at("tiny image file: installed and verified"), "{said}");
        assert_eq!(said.matches("a snapshot of STATE and DATA needs").count(), 1, "said once, at the end: {said}");
        assert_eq!(model_words(&model, &models), "installed");

        // Again: nothing to do, and nobody is asked.
        let nobody = |_: Part| NOBODY.to_string();
        assert_eq!(
            words(&install_from(&roots, &model, &nobody, &mut Vec::new(), &LIMITS)),
            ("nothing", "tiny is installed and verified; nothing to do")
        );
        fs::remove_dir_all(&roots.parent).unwrap();
    }

    /// A model that was installed before a model had an image file gets the
    /// file at its next install, and the model file is not asked for again.
    #[test]
    fn a_model_without_its_image_file_gets_it_and_nothing_else_is_asked_for() {
        let roots = temp_roots("model-images-only");
        populate(&roots);
        let model = tiny("tiny", CONTENT);
        let models = models_dir(&roots);
        assert_eq!(words(&import_with(&roots, &model, Part::Model, CONTENT, &mut Vec::new(), &LIMITS)), ("done", ""));
        assert_eq!(
            model_words(&model, &models),
            "installed, text only: its image file (0 MB) is not installed (installing the model again fetches it)"
        );
        let (url, heads) = serve(vec![step(|_| Answer::new("HTTP/1.1 200 OK", IMAGES))]);
        let mut out = Vec::new();
        assert_eq!(words(&install_from(&roots, &model, &both(&url), &mut out, &LIMITS)), ("done", ""));
        assert_eq!(paths(&heads), ["/images.gguf"], "the one file that was missing");
        assert_eq!(native::installed_part(&model, Part::Images, &models), Installed::Verified);
        assert_eq!(model_words(&model, &models), "installed");
        fs::remove_dir_all(&roots.parent).unwrap();
    }

    /// An image file that does not come leaves the model as it is, and the
    /// failure says what the model can do meanwhile. A model file that does
    /// not come ends the install there: its image file is not asked for.
    #[test]
    fn an_image_file_that_does_not_come_leaves_the_model_installed_and_says_so() {
        let roots = temp_roots("model-images-fail");
        populate(&roots);
        let model = tiny("tiny", CONTENT);
        let models = models_dir(&roots);
        let (url, heads) = serve(vec![
            step(|_| Answer::new("HTTP/1.1 200 OK", CONTENT)),
            step(|_| Answer::new("HTTP/1.1 502 Bad Gateway", b"")),
        ]);
        let outcome = install_from(&roots, &model, &both(&url), &mut Vec::new(), &LIMITS);
        let (kind, said) = words(&outcome);
        assert_eq!(kind, "failed");
        assert!(said.contains("502"), "{said}");
        assert!(said.ends_with(". Tiny is installed and reads text alone until its image file is: installing it again fetches the file"), "{said}");
        assert_eq!(paths(&heads), ["/model.gguf", "/images.gguf"]);
        assert_eq!(
            (native::installed(&model, &models), native::installed_part(&model, Part::Images, &models)),
            (Installed::Verified, Installed::No)
        );
        assert_eq!(names(&model, &models), ["tiny.gguf", "verified"], "no empty download of the image file is left");

        // No room for the image file: refused, and the model stays.
        let tight = |_: &Path| -> io::Result<u64> { Ok(RESERVE_BYTES + 10) };
        let outcome = install_from(&roots, &model, &|_| NOBODY.to_string(), &mut Vec::new(), &Limits { check_every: 8, free: &tight });
        let (kind, said) = words(&outcome);
        assert_eq!(kind, "refused");
        assert!(said.contains("the image file of Tiny needs 0 MB plus a reserve of"), "{said}");
        assert!(said.ends_with(". Tiny is installed and reads text alone until its image file is"), "{said}");

        // The model file does not come: the install ends there.
        let other = tiny("other", CONTENT);
        let (url, heads) = serve(vec![step(|_| Answer::new("HTTP/1.1 502 Bad Gateway", b""))]);
        let outcome = install_from(&roots, &other, &both(&url), &mut Vec::new(), &LIMITS);
        assert_eq!(words(&outcome).0, "failed");
        assert!(!words(&outcome).1.contains("reads text alone"), "nothing is installed: {}", words(&outcome).1);
        assert_eq!(paths(&heads), ["/model.gguf"]);
        fs::remove_dir_all(&roots.parent).unwrap();
    }

    /// The image file by upload: read whole, checked against its own size
    /// and sha256, with a record of its own; the model file is not touched,
    /// and a model file sent under its name is refused.
    #[test]
    fn the_image_file_read_whole_is_installed_with_a_record_of_its_own() {
        let roots = temp_roots("model-import-images");
        populate(&roots);
        let model = tiny("tiny", CONTENT);
        let models = models_dir(&roots);
        // The image file first, on a machine that has nothing of the model yet.
        let mut out = Vec::new();
        assert_eq!(words(&import_with(&roots, &model, Part::Images, IMAGES, &mut out, &LIMITS)), ("done", ""));
        assert_eq!(names(&model, &models), ["tiny-images.gguf", "verified-images"]);
        assert_eq!(
            (native::installed(&model, &models), native::installed_part(&model, Part::Images, &models)),
            (Installed::No, Installed::Verified)
        );
        let said = String::from_utf8(out).unwrap();
        assert!(said.contains("tiny image file: reading tiny-images.gguf") && said.contains("tiny image file: installed and verified"), "{said}");
        assert_eq!(model_words(&model, &models), "not installed; its image file: installed");
        assert_eq!(
            words(&import_with(&roots, &model, Part::Images, &b"x"[..], &mut Vec::new(), &LIMITS)),
            ("nothing", "tiny image file is installed and verified; nothing to do")
        );

        // The model file sent as the image file is another size: refused, nothing kept.
        let other = tiny("other", CONTENT);
        let outcome = import_with(&roots, &other, Part::Images, CONTENT, &mut Vec::new(), &LIMITS);
        let (kind, said) = words(&outcome);
        assert_eq!(kind, "refused");
        assert!(said.contains("the file runs past") && said.contains("the size of tiny-images.gguf"), "{said}");
        assert_eq!(names(&other, &models), Vec::<String>::new());

        // The model file then: it says nothing of text alone, since the image file is there.
        let mut out = Vec::new();
        assert_eq!(words(&import_with(&roots, &model, Part::Model, CONTENT, &mut out, &LIMITS)), ("done", ""));
        assert!(!String::from_utf8(out).unwrap().contains("reads text alone"));
        // And on a machine without the image file it does.
        let mut out = Vec::new();
        assert_eq!(words(&import_with(&roots, &other, Part::Model, CONTENT, &mut out, &LIMITS)), ("done", ""));
        let said = String::from_utf8(out).unwrap();
        assert!(said.contains("other: it reads text alone until its image file is there too (tiny-images.gguf, 0 MB)"), "{said}");
        fs::remove_dir_all(&roots.parent).unwrap();
    }

    /// A check hashes both files, each against its own figures; an image
    /// file that is not there is nothing to check.
    #[test]
    fn a_check_hashes_the_image_file_as_well() {
        let roots = temp_roots("model-verify-images");
        populate(&roots);
        let model = tiny("tiny", CONTENT);
        let models = models_dir(&roots);
        assert_eq!(words(&import_with(&roots, &model, Part::Model, CONTENT, &mut Vec::new(), &LIMITS)), ("done", ""));
        let mut out = Vec::new();
        assert_eq!(words(&verify_command(&roots, &model, &mut out)), ("done", ""));
        let said = String::from_utf8(out).unwrap();
        assert!(said.contains("tiny: verified") && !said.contains("image file"), "{said}");

        assert_eq!(words(&import_with(&roots, &model, Part::Images, IMAGES, &mut Vec::new(), &LIMITS)), ("done", ""));
        let mut out = Vec::new();
        assert_eq!(words(&verify_command(&roots, &model, &mut out)), ("done", ""));
        let said = String::from_utf8(out).unwrap();
        assert!(said.contains("tiny: verified") && said.contains("tiny image file: verified"), "{said}");

        // An image file that is not the catalogue's goes, with its record; the model file stays.
        let mut changed = IMAGES.to_vec();
        changed[0] ^= 1;
        fs::write(model.path_of(Part::Images, &models), &changed).unwrap();
        let outcome = verify_command(&roots, &model, &mut Vec::new());
        let (kind, said) = words(&outcome);
        assert_eq!(kind, "failed");
        assert!(said.contains("the sha256 of tiny-images.gguf is "), "{said}");
        assert_eq!(names(&model, &models), ["tiny.gguf", "verified"]);
        assert_eq!(native::installed(&model, &models), Installed::Verified);
        fs::remove_dir_all(&roots.parent).unwrap();
    }

    /// A file a release with another catalogue left in a model's directory
    /// is removed at the model's next install, and said: nothing loads it.
    /// The model's own files, what a download of them is called and their
    /// records stay.
    #[test]
    fn a_file_of_another_release_is_removed_at_an_install() {
        let roots = temp_roots("model-strangers");
        populate(&roots);
        let model = tiny("tiny", CONTENT);
        let models = models_dir(&roots);
        assert_eq!(words(&import_with(&roots, &model, Part::Model, CONTENT, &mut Vec::new(), &LIMITS)), ("done", ""));
        let dir = model.dir(&models);
        fs::write(dir.join("mmproj-Tiny-BF16.gguf"), vec![0u8; 3 * 1024 * 1024]).unwrap();
        fs::write(dir.join("verified.tmp"), b"a record on its way").unwrap();
        fs::create_dir(dir.join("kept-directory")).unwrap();
        fs::write(model.partial_of(Part::Images, &models), &IMAGES[..10]).unwrap();
        let rest = IMAGES[10..].to_vec();
        let (url, heads) = serve(vec![step(move |head| {
            assert_eq!(range_start(head), Some(10), "the image file's download goes on from what was there");
            Answer::new("HTTP/1.1 206 Partial Content", &rest).header(format!("content-range: bytes 10-{}/{}", IMAGES.len() - 1, IMAGES.len()))
        })]);
        let mut out = Vec::new();
        assert_eq!(words(&install_from(&roots, &model, &both(&url), &mut out, &LIMITS)), ("done", ""));
        assert_eq!(paths(&heads), ["/images.gguf"]);
        let said = String::from_utf8(out).unwrap();
        assert!(said.contains("tiny: removed mmproj-Tiny-BF16.gguf (3 MB), a file of another release of embraOS"), "{said}");
        assert_eq!(said.matches(": removed ").count(), 1, "{said}");
        assert_eq!(names(&model, &models), ["kept-directory", "tiny-images.gguf", "tiny.gguf", "verified", "verified-images", "verified.tmp"]);
        assert_eq!(own_names(&model, &models).len(), 6);
        fs::remove_dir_all(&roots.parent).unwrap();
    }

    #[test]
    fn the_models_are_in_no_snapshot_and_a_restore_leaves_them() {
        let roots = temp_roots("model-snapshot");
        populate(&roots);
        let model = tiny("tiny", CONTENT);
        let models = models_dir(&roots);
        assert_eq!(words(&import_with(&roots, &model, Part::Model, CONTENT, &mut Vec::new(), &LIMITS)).0, "done");
        assert_ne!(MODELS_SUBDIR, crate::paths::DATABASE_DIR);
        assert_ne!(MODELS_SUBDIR, crate::paths::WORKSPACE_DIR);

        let record = match crate::snapshot::create(&roots, "manual", "manual", Some(&release("fjall")), None, &mut Vec::new()).unwrap() {
            crate::snapshot::CreateOutcome::Created(record) => *record,
            crate::snapshot::CreateOutcome::Refused(reason) => panic!("refused: {reason}"),
        };
        let archive = roots.backups.join(&record.name).join(crate::paths::ARCHIVE);
        let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(File::open(archive).unwrap()));
        let members: Vec<String> = tar.entries().unwrap().map(|e| e.unwrap().path().unwrap().to_string_lossy().into_owned()).collect();
        assert!(members.iter().any(|m| m.starts_with("data/wardsondb")), "{members:?}");
        assert!(!members.iter().any(|m| m.contains("models") || m.contains("tiny")), "{members:?}");

        // The machine runs on: the model is removed and another file comes.
        fs::write(model.dir(&models).join("later"), b"after the snapshot").unwrap();
        fs::write(roots.state().join("soul.sha256"), "tampered").unwrap();
        let restored = crate::snapshot::restore(&roots, &record.name, Some(&release("fjall")), &mut Vec::new()).unwrap();
        assert!(matches!(restored, crate::snapshot::RestoreOutcome::Restored));
        assert_eq!(fs::read_to_string(roots.state().join("soul.sha256")).unwrap(), "abc", "STATE is the snapshot's");
        assert_eq!(names(&model, &models), ["later", "tiny.gguf", "verified"], "the models' directory is as the machine left it");
        assert_eq!(native::installed(&model, &models), Installed::Verified);
        fs::remove_dir_all(&roots.parent).unwrap();
    }
}
