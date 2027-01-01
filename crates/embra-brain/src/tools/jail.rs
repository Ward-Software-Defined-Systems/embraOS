//! The workspace jail, in one module.
//!
//! Three checks, each named by the question it answers:
//!
//! - [`lexical`] is the string check every workspace tool runs first. A
//!   relative path is joined under the root, a `..` component is refused,
//!   and the result has to start with the root component-wise, so
//!   `/embra/workspace-evil/x` is not under `/embra/workspace`. It never
//!   touches the filesystem; a symlink is invisible to it.
//! - [`real`] is for a path that is written or created. The nearest
//!   existing ancestor is canonicalized and checked against the canonical
//!   root before any directory is created, and the path is rebuilt under
//!   it. A write through a link that stays inside lands on the link's
//!   target; a link that leaves is refused and nothing is created outside;
//!   a dangling link is refused by name.
//! - [`real_parent`] is for a path that is removed or moved away. The
//!   parent goes through [`real`]; the final component stays as named, so
//!   a symlink is unlinked and never followed.
//!
//! [`fence_owned_dirs`] is the writers' fence, run on the path as resolved
//! and on the real path: nothing under a `.git` component or under the
//! workspace `.ssh` directory is written, created, moved into or removed.
//!
//! [`within`] is the component-wise comparison of a canonical path with a
//! canonical root, for a caller that canonicalized itself (`file_patch`).
//!
//! [`readable`] is the read jail: the model's readers reach every path by
//! its real path except the places that hold the operator's secrets
//! ([`read_denied`]).

use std::path::{Path, PathBuf};

/// The lexical check. Accepts an absolute path under `root` or a path
/// relative to it (`repo`, `./repo` and `<root>/repo` resolve alike); an
/// empty path is the root. Returns the absolute path as text, or a uniform
/// `Denied:` message.
pub(crate) fn lexical(root: &str, path: &str) -> Result<String, String> {
    let trimmed = path.trim();
    let resolved = if trimmed.is_empty() {
        root.to_string()
    } else if trimmed.starts_with('/') {
        trimmed.to_string()
    } else {
        let rel = trimmed.trim_start_matches("./");
        format!("{}/{}", root, rel)
    };
    // `..` is refused outright in either form: `../etc/passwd` and
    // `<root>/../etc/passwd` would both leave the root once the kernel
    // resolved them, and this check is lexical.
    if resolved.split('/').any(|seg| seg == "..") {
        return Err(format!(
            "Denied: path '{}' contains a '..' component",
            resolved
        ));
    }
    // Component-wise, not a string prefix: `/embra/workspace-evil/x` has
    // the root as a prefix of its text and is not under it.
    if !Path::new(&resolved).starts_with(root) {
        return Err(format!(
            "Denied: path '{}' resolves outside {}",
            resolved, root
        ));
    }
    Ok(resolved)
}

/// What [`real`] answers for a path that is about to be written or created.
#[derive(Debug)]
pub(crate) struct Real {
    /// The canonical root, for a caller that checks a directory under it.
    pub(crate) root: PathBuf,
    /// The canonical nearest existing ancestor of the path. A caller
    /// measures free space on it, or checks it against a refused directory.
    pub(crate) ancestor: PathBuf,
    /// The path to operate on: the components that do not exist yet, under
    /// the canonical ancestor; the ancestor itself when the path exists.
    pub(crate) path: PathBuf,
}

/// The canonical check for a path that is written or created. `lexical`
/// has passed [`lexical`] under `root`. Nothing is created here.
pub(crate) async fn real(root: &Path, lexical: &Path) -> Result<Real, String> {
    let root_canon = tokio::fs::canonicalize(root)
        .await
        .map_err(|e| format!("Error: failed to resolve {}: {e}", root.display()))?;
    let anc = nearest_existing_ancestor(lexical).await;
    let ancestor = match tokio::fs::canonicalize(&anc).await {
        Ok(p) => p,
        // Present by `symlink_metadata`, absent by `canonicalize`: a
        // dangling link, which nothing is written through.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(format!(
                "Denied: path '{}' is a dangling symbolic link at {}; file_delete it first",
                lexical.display(),
                anc.display()
            ));
        }
        Err(e) => return Err(format!("Error: failed to resolve {}: {e}", anc.display())),
    };
    if !within(&ancestor, &root_canon) {
        return Err(format!(
            "Denied: path '{}' resolves outside {} (real path {})",
            lexical.display(),
            root.display(),
            ancestor.display()
        ));
    }
    let path = match lexical.strip_prefix(&anc) {
        // An empty remainder (the path itself exists) is not joined:
        // `join("")` appends a separator, and rename(2) refuses `file/`.
        Ok(rest) if !rest.as_os_str().is_empty() => ancestor.join(rest),
        _ => ancestor.clone(),
    };
    Ok(Real { root: root_canon, ancestor, path })
}

/// The canonical check for a path that is removed or moved away: the
/// parent through [`real`], the final component as named. The root itself
/// is refused. Answers the canonical root with the path, for the caller's
/// fence ([`fence_owned_dirs`]).
pub(crate) async fn real_parent(root: &Path, lexical: &Path) -> Result<(PathBuf, PathBuf), String> {
    let (Some(parent), Some(name)) = (lexical.parent(), lexical.file_name()) else {
        return Err(format!(
            "Denied: path '{}' names no entry under {}",
            lexical.display(),
            root.display()
        ));
    };
    if !parent.starts_with(root) {
        return Err(format!(
            "Denied: path '{}' is the root {} itself; nothing is removed or moved",
            lexical.display(),
            root.display()
        ));
    }
    let parent = real(root, parent).await?;
    Ok((parent.root, parent.path.join(name)))
}

/// Whether a canonical path lies under a canonical root, component-wise.
pub(crate) fn within(canonical: &Path, root: &Path) -> bool {
    canonical.starts_with(root)
}

/// The directory git owns. A writer never creates, changes or removes
/// anything under a `.git` component: a hook planted there would run as
/// root the next time a git tool touched the repository, and a
/// `.git/config` could point git anywhere. Reads are not fenced, and a
/// repository as a whole can still be removed or moved.
pub(crate) const GIT_DIR: &str = ".git";

/// Refuses a path with a `.git` component. Every writer runs it, through
/// [`fence_owned_dirs`], on the path as resolved and on the real path (a
/// link into `.git` is refused by where it leads); the git tools reach the
/// directory through git.
pub(crate) fn fence_git_dir(path: &Path) -> Result<(), String> {
    if path.components().any(|c| c.as_os_str() == GIT_DIR) {
        return Err(format!(
            "Denied: path '{}' is inside a .git directory, which the git tools own; nothing is written there",
            path.display()
        ));
    }
    Ok(())
}

/// The directory ssh owns, directly under the workspace root (`$HOME` is
/// the workspace): `/ssh-keygen` writes the key pair there (and its
/// `remove` and `rotate` delete it) and ssh its known hosts, and a client
/// configuration there would be read by every
/// ssh the OS runs, git's included; a configuration can name a command for
/// ssh to run. A writer never creates, changes or removes anything under
/// it. The private key is read-jailed besides ([`read_denied`]). A `.ssh`
/// elsewhere, inside a repository, is an ordinary directory.
pub(crate) const SSH_DIR: &str = ".ssh";

/// The git configuration directory under `$HOME`, which is the workspace:
/// where a git looks for its user's `attributes` and `ignore`. Every git the
/// brain runs is told to look elsewhere (`XDG_CONFIG_HOME`,
/// `engineering::git`), and the global config file itself is under STATE
/// (`GIT_CONFIG_GLOBAL`), out of reach; this closes the directory beside it
/// the same way as `.ssh`.
pub(crate) const GIT_CONFIG_DIR: &str = ".config/git";

/// The Guardian's build tree under the workspace: the scaffolded projects
/// and the shared target directory holding the built `.wasm` artifacts boot
/// reconcile loads. A writer never creates, changes or removes anything
/// under it: an artifact put there would load as a built tool (its hash is
/// checked at boot besides, `guardian::artifact_check`), and a cargo
/// configuration planted there would reach the next build. The Guardian
/// writes it itself (`embra_guardian::scaffold`, `build`).
pub(crate) const GUARDIAN_DIR: &str = ".guardian";

/// The writers' fence: any `.git` component ([`fence_git_dir`]),
/// `<root>/.ssh`, `<root>/.config/git` and `<root>/.guardian`. `root` is
/// the jail root `path` is under: the configured root for a path as
/// resolved, the canonical root (`Real::root`) for a real path.
pub(crate) fn fence_owned_dirs(root: &Path, path: &Path) -> Result<(), String> {
    fence_git_dir(path)?;
    if path.starts_with(root.join(SSH_DIR)) {
        return Err(format!(
            "Denied: path '{}' is inside the workspace SSH directory, which /ssh-keygen and ssh own; nothing is written there",
            path.display()
        ));
    }
    if path.starts_with(root.join(GIT_CONFIG_DIR)) {
        return Err(format!(
            "Denied: path '{}' is inside the workspace git configuration directory (~/.config/git), where a git looks for its user's attributes and ignore rules; nothing is written there",
            path.display()
        ));
    }
    if path.starts_with(root.join(GUARDIAN_DIR)) {
        return Err(format!(
            "Denied: path '{}' is inside the Guardian build tree (.guardian), which the Guardian owns; nothing is written there",
            path.display()
        ));
    }
    Ok(())
}

/// Walk up from `p` until a component exists (by `symlink_metadata`, so a
/// dangling link counts as existing and is refused by [`real`] instead of
/// silently built beside).
pub(crate) async fn nearest_existing_ancestor(p: &Path) -> PathBuf {
    let mut cur = p.to_path_buf();
    loop {
        if tokio::fs::symlink_metadata(&cur).await.is_ok() {
            return cur;
        }
        match cur.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => cur = parent.to_path_buf(),
            _ => return PathBuf::from("/"),
        }
    }
}

// ── The read jail ─────────────────────────────────────────────────────────

/// Why a read was refused.
#[derive(Debug)]
pub(crate) enum ReadRefusal {
    /// The path does not exist. The caller words it as it always has.
    NotFound(PathBuf),
    /// Its real path is one the model's readers do not reach.
    Denied(String),
    /// The path could not be resolved for another reason.
    Io(PathBuf, std::io::Error),
}

impl std::fmt::Display for ReadRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ReadRefusal::NotFound(p) => write!(f, "File not found: {}", p.display()),
            ReadRefusal::Denied(msg) => f.write_str(msg),
            ReadRefusal::Io(p, e) => write!(f, "Failed to resolve {}: {e}", p.display()),
        }
    }
}

/// The read jail, for every path whose file the model is shown (`file_read`,
/// `document_read`, `file_copy`'s source, `image_view`, the images of
/// `image_generate` and `native_ask`, a file the operator attaches). The path
/// resolves as `file_read` always resolved it (`media::store::resolve_read_path`:
/// absolute as given, relative under the workspace), is canonicalized, and
/// is refused when its real path is one of [`read_denied`]'s. Everything
/// else stays readable: `/etc`, the other service logs, the workspace. The
/// path returned is the real one.
pub(crate) async fn readable(path: &str) -> Result<PathBuf, ReadRefusal> {
    readable_at(crate::media::store::resolve_read_path(path)).await
}

/// The read jail for a path that is resolved already, taken as it stands.
pub(crate) async fn readable_at(lexical: PathBuf) -> Result<PathBuf, ReadRefusal> {
    // The path as written first: a refused place is refused whether or
    // not the file exists, so a refusal says nothing about what STATE
    // holds. The real path is checked again below, for a link.
    if let Some(reason) = read_denied(&lexical) {
        return Err(ReadRefusal::Denied(format!(
            "Denied: {} is {reason}; nothing is read",
            lexical.display()
        )));
    }
    let canonical = match tokio::fs::canonicalize(&lexical).await {
        Ok(p) => p,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(ReadRefusal::NotFound(lexical));
        }
        Err(e) => return Err(ReadRefusal::Io(lexical, e)),
    };
    if let Some(reason) = read_denied(&canonical) {
        let real = if canonical == lexical {
            String::new()
        } else {
            format!(" (real path {})", canonical.display())
        };
        return Err(ReadRefusal::Denied(format!(
            "Denied: {} is {reason}{real}; nothing is read",
            lexical.display()
        )));
    }
    Ok(canonical)
}

/// The path of what a handle holds, whatever its name leads to by now.
pub(crate) fn through(file: &impl std::os::fd::AsRawFd) -> PathBuf {
    format!("/proc/self/fd/{}", file.as_raw_fd()).into()
}

/// The read rule asked of a file that is open: where its handle leads.
/// Between the look at a path and the open by it another dispatch (a cron
/// job runs beside a turn) can put a link where a directory stood. So every
/// reader asks this before it reads.
pub(crate) fn opened(file: &impl std::os::fd::AsRawFd) -> Result<(), String> {
    let leads_to = std::fs::read_link(through(file))
        .map_err(|e| format!("Denied: where the opened file leads could not be read ({e}); nothing is read"))?;
    match read_denied(&leads_to) {
        Some(reason) => Err(format!("Denied: the file that was opened is {reason}; nothing is read")),
        None => Ok(()),
    }
}

/// The same question for what an operator takes out of the workspace: the
/// handle leads under `root`, whose links are resolved.
pub(crate) fn opened_in(root: &Path, file: &impl std::os::fd::AsRawFd) -> Result<(), String> {
    match std::fs::read_link(through(file)) {
        Ok(leads_to) if leads_to.starts_with(root) => Ok(()),
        Ok(leads_to) => Err(format!("the file that was opened is {}, outside {}; nothing is read", leads_to.display(), root.display())),
        Err(e) => Err(format!("where the opened file leads could not be read ({e}); nothing is read")),
    }
}

/// A whole file of at most `max` bytes, by the path [`readable`] returned.
/// What it is, how large it is and where it leads are asked of the handle
/// it is read from. What is not a regular file is refused before it is
/// opened as well: a pipe's open waits for a writer.
pub(crate) async fn read_whole(path: &Path, max: usize) -> Result<Vec<u8>, String> {
    use tokio::io::AsyncReadExt;
    let shown = path.display();
    let said = |e: std::io::Error| format!("{shown}: {e}");
    let checked = |md: std::fs::Metadata| match md.len() {
        _ if !md.is_file() => Err(format!("{shown} is not a file")),
        bytes if bytes > max as u64 => Err(format!("{shown} is {bytes} bytes; the limit is {max} bytes")),
        bytes => Ok(bytes as usize),
    };
    checked(tokio::fs::metadata(path).await.map_err(said)?)?;
    let file = tokio::fs::File::open(path).await.map_err(said)?;
    opened(&file)?;
    let mut bytes = Vec::with_capacity(checked(file.metadata().await.map_err(said)?)?);
    file.take(max as u64 + 1).read_to_end(&mut bytes).await.map_err(said)?;
    if bytes.len() > max {
        return Err(format!("{shown} is larger than the limit of {max} bytes"));
    }
    Ok(bytes)
}

/// Whether a path is the swarm service's log or the log of its run before
/// (`<log>.prev`, which embrad keeps beside it).
fn is_the_swarm_services_log(path: &Path) -> bool {
    let log = Path::new(embra_boot::swarm::LOG_PATH);
    path == log || path == log.with_extension("log.prev")
}

/// The operator's STATE partition.
const STATE_ROOT: &str = "/embra/state";
/// STATE's folder of certificate authorities, readable but for a private
/// key ([`state_refusal`]).
const STATE_CA_DIR: &str = "ca-certificates";
/// The operator's drop-in directories under STATE, readable: the CA
/// certificates, the seed packs, the importable identities, the models.
const STATE_READABLE_DIRS: &[&str] =
    &[STATE_CA_DIR, "seed-knowledge", "imported-intelligence", "models"];
/// The plain STATE files that hold no secret, readable. `halt_reason` is
/// read through the intelligence: the OS has no shell.
const STATE_READABLE_FILES: &[&str] = &["halt_reason", "timezone", "api_provider", "guardian_declined"];

/// The places the model's readers do not reach, by canonical path: the
/// process tables (a service's command line and environment carry keys),
/// STATE except the operator's drop-ins (a private key among the
/// certificates is refused by what it holds) and four plain files, the
/// database's own files, the backups on DATA (each a copy of STATE), the
/// swarm service's files on DATA and its log on the tmpfs (what other
/// instances wrote, raw), the
/// ledger's database's files on DATA and its keys on the tmpfs, the QNM
/// service's files on DATA (its own records, which name what the swarm
/// service told it), the
/// services' keys and their tokens for the trust service on the tmpfs, and
/// the workspace SSH key, the Wi-Fi passphrases as the supplicant is given
/// them, and the display console's log and profile, which carry the web
/// console's access token. `Some` names the rule.
pub(crate) fn read_denied(canonical: &Path) -> Option<&'static str> {
    if canonical.starts_with("/proc") {
        return Some("the process tables");
    }
    if canonical.starts_with("/embra/data/wardsondb") {
        return Some("the database files");
    }
    // The services' keys on the tmpfs, the model server's among them.
    if canonical.starts_with(embra_boot::native_model::KEYS_DIR) {
        return Some("the services' keys");
    }
    // The services' tokens for the trust service, which mints a
    // certificate for the holder of a service's token.
    if canonical.starts_with(embra_common::tls::TOKENS_DIR) {
        return Some("the services' tokens");
    }
    if canonical.starts_with("/embra/data/backups") {
        return Some("the backups on DATA (they carry the operator's STATE)");
    }
    // The epoch's charter and logs, as the swarm service keeps them: what
    // other instances wrote, raw. The intelligence reads an epoch through
    // swarm_status and the blocks of a swarm turn, where another
    // instance's text is shown as such.
    if canonical.starts_with(embra_boot::swarm::DATA_DIR) {
        return Some("the swarm service's own files (swarm_status shows the epoch)");
    }
    // The swarm service's log on the tmpfs, this run's and the one before
    // it: it holds words of other machines (the words an epoch was ended
    // or voided with, a removal's reason), with their control characters
    // taken out and nothing else. system_logs returns its lines as another
    // instance's text is shown; a reader of the file would return them raw.
    if is_the_swarm_services_log(canonical) {
        return Some("the swarm service's log, which holds words of other machines as they were written (system_logs with service embra-swarmd returns it)");
    }
    // The epochs' ledgers as their database stores them: the records of
    // other instances, raw, and each stream's signing key.
    if canonical.starts_with(embra_boot::swarm::LEDGER_DATA_DIR) {
        return Some("the ledger's database's own files");
    }
    // What the QNM service keeps (embraOS-QNM, experimental): the model it
    // learned and the tool calls it recorded to learn from, in its own
    // form. Those records name what it was told, by the swarm service of
    // other machines too, and no reader here shows such a name as another
    // instance's text is shown. The intelligence reads how the service
    // stands in system_status.
    if canonical.starts_with(embra_boot::qnm::STORE_DIR) {
        return Some("the QNM service's own files (system_status says how the service stands)");
    }
    // What the ledger's database is started with: its API key and its
    // certificates' keys.
    if canonical.starts_with(embra_boot::swarm::LEDGER_FILES_DIR) {
        return Some("the ledger's database's keys");
    }
    // The key by either of its names: the workspace is DATA's `workspace`
    // directory, bound at its own path, and a real path crosses no mount.
    if by_its_workspace_name(canonical).as_ref() == Path::new("/embra/workspace/.ssh/id_ed25519") {
        return Some("the workspace SSH key");
    }
    // The supplicant's configuration as embrad renders it: the stored
    // file is on STATE and refused below, this copy is on the tmpfs.
    if canonical.starts_with(embra_boot::wifi::SECRET_DIR) {
        return Some("the Wi-Fi passphrases");
    }
    // The web console's access token as the display console leaves it on
    // the tmpfs: its launcher logs the address of the page it loads, with
    // the token, and its browser profile holds what the page stored. The
    // token's own file is on STATE and refused below.
    if embra_boot::web_token::left_by_the_display_console(canonical) {
        return Some("the display console's own files (its log and its profile carry the web console's access token)");
    }
    state_refusal(Path::new(STATE_ROOT), canonical)
}

/// The read rule on STATE: its drop-in directories and four plain files,
/// and of the certificate folder what is no private key. A folder of
/// certificates that was seeded from the directory its authority was made
/// in can hold the authority's key, which nothing on the machine uses.
fn state_refusal(state: &Path, canonical: &Path) -> Option<&'static str> {
    let rest = canonical.strip_prefix(state).ok()?;
    let mut parts = rest.components();
    let first = parts.next().map(|c| c.as_os_str().to_string_lossy().into_owned());
    match first.as_deref() {
        Some(STATE_CA_DIR) if holds_a_private_key(canonical) => Some("a private key in the folder of certificate authorities"),
        Some(name) if STATE_READABLE_DIRS.contains(&name) => None,
        Some(name) if STATE_READABLE_FILES.contains(&name) && parts.next().is_none() => None,
        _ => Some("the operator's STATE partition"),
    }
}

/// How much of a file [`holds_a_private_key`] looks at in one go.
const KEY_LOOK_BYTES: usize = 64 * 1024;

/// Whether a file carries a PEM private key of any kind, wherever in it.
fn holds_a_private_key(path: &Path) -> bool {
    use std::io::Read;
    const LABEL: &[u8] = b"PRIVATE KEY-----";
    if !std::fs::metadata(path).is_ok_and(|m| m.is_file()) {
        return false;
    }
    let Ok(mut file) = std::fs::File::open(path) else { return false };
    let (mut seen, mut buf) = (Vec::new(), vec![0u8; KEY_LOOK_BYTES]);
    while let Ok(read @ 1..) = file.read(&mut buf) {
        seen.extend_from_slice(&buf[..read]);
        if seen.windows(LABEL.len()).any(|w| w == LABEL) {
            return true;
        }
        // The label may lie across two reads.
        seen.drain(..seen.len().saturating_sub(LABEL.len() - 1));
    }
    false
}

// `pub(crate)`: every writer's canonical check (`jail::real`) and
// file_patch's re-verification run against this root.
pub(crate) const WORKSPACE_ROOT: &str = "/embra/workspace";

/// Where the workspace's files are on DATA: embrad binds this directory at
/// [`WORKSPACE_ROOT`] (`embrad/src/mount.rs`), so a file of the workspace
/// has two names, and `canonicalize` resolves links, not mounts. The
/// writers take the workspace's own name alone; a reader that refuses a
/// file of the workspace refuses it by both.
const WORKSPACE_ON_DATA: &str = "/embra/data/workspace";

/// A path by its name under the workspace, where it names a file of
/// DATA's `workspace` directory; any other path as it is.
fn by_its_workspace_name(canonical: &Path) -> std::borrow::Cow<'_, Path> {
    match canonical.strip_prefix(WORKSPACE_ON_DATA) {
        Ok(rest) => std::borrow::Cow::Owned(Path::new(WORKSPACE_ROOT).join(rest)),
        Err(_) => std::borrow::Cow::Borrowed(canonical),
    }
}

/// Resolve a workspace-scoped tool path: the lexical half of the jail
/// (`jail::lexical` under `WORKSPACE_ROOT`). Accepts either an absolute
/// path under `/embra/workspace/` or a path relative to `/embra/workspace/`
/// (so `repo`, `./repo`, and `/embra/workspace/repo` all resolve to the
/// same form). Returns the absolute path as text or a uniform `Denied:`
/// rejection message.
///
/// Empty input resolves to the workspace root. Leading `./` is stripped
/// before joining so `./repo` and `repo` are equivalent. `..` segments
/// in either form are rejected outright as a defense against traversal.
/// The check is lexical: a writer runs `jail::real` (or `jail::real_parent`
/// for a removal) on the result before it touches the filesystem, so a
/// symlink that leaves the workspace is refused by its real path.
///
/// Every git_*, file_*, and dir_* tool routes through this resolver so the
/// accepted path shapes are uniform across the tool surface. Closes
/// Embra_Debug #45 (git_* unification) and #52/#53 (file_* / dir_*
/// unification) — prior to these fixes, git_clone took relative subpaths,
/// the rest of the git family required absolute, and the file/dir family
/// required absolute with a looser helper that skipped the `..` check.
/// `pub(crate)` so guardian_call's `data_file` bridge shares the exact same
/// jail (tools/guardian.rs) instead of growing a second resolver.
pub(crate) fn resolve_workspace_path(path: &str) -> Result<String, String> {
    resolve_in(WORKSPACE_ROOT, path)
}

/// The resolver behind [`resolve_workspace_path`], against any root, so the
/// Guardian's workspace sink can run under a temporary directory in a test.
/// Production callers go through `resolve_workspace_path`.
/// A file the model names for reading, by its real path: the lexical jail
/// (`resolve_in`), the canonical check (`real`, so a link that leaves the
/// workspace is refused), then the read jail on the real path (`denied`,
/// `read_denied` in production). `knowledge_restore`'s file and
/// `knowledge_dump`'s source file come through here, as `guardian_call`'s
/// data file does.
pub(crate) async fn jailed_read_path(
    root: &str,
    raw: &str,
    denied: fn(&Path) -> Option<&'static str>,
) -> Result<PathBuf, String> {
    let resolved = resolve_in(root, raw)?;
    let real = real(Path::new(root), Path::new(&resolved)).await?.path;
    if let Some(reason) = denied(&real) {
        return Err(format!("Denied: '{raw}' is {reason}; nothing is read"));
    }
    Ok(real)
}

pub(crate) fn resolve_in(root: &str, path: &str) -> Result<String, String> {
    super::jail::lexical(root, path)
}

/// The two jail steps of a writer: the lexical check, then the canonical
/// check of what exists (`jail::real`). The path returned is the one to
/// write or create.
pub(crate) async fn jailed_write_path(root: &str, raw: &str) -> Result<PathBuf, String> {
    let lexical = super::jail::lexical(root, raw)?;
    fence_owned_dirs(Path::new(root), Path::new(&lexical))?;
    let real = super::jail::real(Path::new(root), Path::new(&lexical)).await?;
    fence_owned_dirs(&real.root, &real.path)?;
    Ok(real.path)
}

/// A directory opened to be held, and by its own name: a link in its place
/// is not followed.
fn open_dir(at: &Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::File::options().read(true).custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW).open(at)
}

/// From a directory that is held, shown as `seen`, down to the one at
/// `below` it. No link is followed on the way. What is missing is made, or
/// is an error.
fn down(mut held: std::fs::File, seen: &Path, below: &Path, make: bool) -> Result<std::fs::File, String> {
    use std::io::ErrorKind;
    let mut seen = seen.to_path_buf();
    for part in below.components() {
        seen.push(part);
        let at = through(&held).join(part);
        let found = match open_dir(&at) {
            Err(e) if make && e.kind() == ErrorKind::NotFound => match std::fs::create_dir(&at) {
                Err(e) if e.kind() != ErrorKind::AlreadyExists => Err(e),
                _ => open_dir(&at),
            },
            found => found,
        };
        held = found.map_err(|e| match std::fs::symlink_metadata(&at) {
            Ok(there) if there.is_symlink() => format!("{} is a link, and nothing is written through one. Remove the link first", seen.display()),
            _ => format!("{}: {e}", seen.display()),
        })?;
    }
    Ok(held)
}

fn from_the_root(dir: &Path, make: bool) -> Result<std::fs::File, String> {
    let root = Path::new("/");
    let below = dir.strip_prefix(root).map_err(|_| format!("{} is not an absolute path", dir.display()))?;
    down(open_dir(root).map_err(|e| format!("/: {e}"))?, root, below, make)
}

/// A directory, held open. No link is followed on the way to it, and what
/// is missing is made. Another dispatch (a cron job runs beside a turn) can
/// put a link in the place of a directory after the jail's look at a path:
/// what is done through the handle is done in the directory meant.
pub(crate) fn held_dir(dir: &Path) -> Result<std::fs::File, String> {
    from_the_root(dir, true)
}

/// An entry of a directory that is held ([`held_dir`]). Every change a file
/// tool makes is one of its methods. They wait for the disk, so a task makes
/// them through [`change`]. A directory that is made sure of, a file that
/// has to have its writer at once and what a writer takes with it when it is
/// dropped are done where they stand.
#[derive(Debug)]
pub(crate) struct Held {
    dir: std::sync::Arc<std::fs::File>,
    name: std::ffi::OsString,
}

fn entry_of(path: &Path) -> Result<(&Path, std::ffi::OsString), String> {
    match (path.parent(), path.file_name()) {
        (Some(parent), Some(name)) => Ok((parent, name.to_os_string())),
        _ => Err(format!("{} names no entry of a directory", path.display())),
    }
}

/// The entry at a path the jail resolved, to be made there: the directories
/// missing on the way are made.
pub(crate) fn held(path: &Path) -> Result<Held, String> {
    let (parent, name) = entry_of(path)?;
    Ok(Held { dir: from_the_root(parent, true)?.into(), name })
}

/// The entry at a path the jail resolved that is there already, to be
/// changed, moved or removed: a directory that is gone by now is not made
/// again.
pub(crate) fn held_there(path: &Path) -> Result<Held, String> {
    let (parent, name) = entry_of(path)?;
    Ok(Held { dir: from_the_root(parent, false)?.into(), name })
}

/// The entry a file is written to: [`held_there`] where it takes the place
/// of one that is there, [`held`] where it is new.
pub(crate) fn held_for(path: &Path, is_there: bool) -> Result<Held, String> {
    if is_there { held_there(path) } else { held(path) }
}

/// The entry at `below` a directory that is held, shown as `seen`, wherever
/// that directory is by now. Nothing is made on the way.
pub(crate) fn held_below(dir: &std::fs::File, seen: &Path, below: &Path) -> Result<Held, String> {
    let (parent, name) = entry_of(below)?;
    let dir = dir.try_clone().map_err(|e| format!("{}: {e}", seen.display()))?;
    Ok(Held { dir: down(dir, seen, parent, false)?.into(), name })
}

impl Held {
    /// The entry, by its directory's handle.
    fn path(&self) -> PathBuf {
        through(&*self.dir).join(&self.name)
    }

    /// The entry of another name beside this one, the name made of this
    /// one's.
    pub(crate) fn beside(&self, name: impl FnOnce(&str) -> String) -> Held {
        Held { dir: self.dir.clone(), name: name(&self.name.to_string_lossy()).into() }
    }

    pub(crate) fn name(&self) -> &std::ffi::OsStr {
        &self.name
    }

    /// A new file, for writing and for reading it back. What stands there
    /// already, a link too, is an error.
    pub(crate) fn new_file(&self) -> std::io::Result<std::fs::File> {
        std::fs::File::options().read(true).write(true).create_new(true).open(self.path())
    }

    /// The file, to be written at its end; made when there is none. A link
    /// is not followed.
    pub(crate) fn appended(&self) -> std::io::Result<std::fs::File> {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::File::options().create(true).append(true).custom_flags(libc::O_NOFOLLOW).open(self.path())
    }

    pub(crate) fn make_dir(&self) -> std::io::Result<()> {
        std::fs::create_dir(self.path())
    }

    /// The directory that is the entry, held. A link is not one.
    pub(crate) fn as_dir(&self) -> std::io::Result<std::fs::File> {
        open_dir(&self.path())
    }

    /// A link to `target`, as it is written.
    pub(crate) fn make_link(&self, target: &Path) -> std::io::Result<()> {
        std::os::unix::fs::symlink(target, self.path())
    }

    /// The entry gets another name; what stands at that name goes, as a
    /// rename has it.
    pub(crate) fn rename(&self, to: &Held) -> std::io::Result<()> {
        std::fs::rename(self.path(), to.path())
    }

    /// A file or a link: the link itself goes.
    pub(crate) fn remove_file(&self) -> std::io::Result<()> {
        std::fs::remove_file(self.path())
    }

    pub(crate) fn remove_dir(&self) -> std::io::Result<()> {
        std::fs::remove_dir(self.path())
    }

    /// A directory with all it holds; no link in it is followed.
    pub(crate) fn remove_dir_all(&self) -> std::io::Result<()> {
        std::fs::remove_dir_all(self.path())
    }

    /// Has the disk take what was changed among the directory's names.
    pub(crate) fn sync(&self) -> std::io::Result<()> {
        self.dir.sync_all()
    }
}

/// Runs a change on a thread that may wait for the disk. The handles it goes
/// by are its own: a call that is dropped meanwhile (the operator's /stop,
/// the time limit) leaves a change that has begun to end where it was meant.
pub(crate) async fn change<T: Send + 'static>(change: impl FnOnce() -> Result<T, String> + Send + 'static) -> Result<T, String> {
    tokio::task::spawn_blocking(change).await.map_err(|e| format!("the change was not carried to its end: {e}"))?
}

/// The two jail steps of a remover: the lexical check, then the canonical
/// check of the parent (`jail::real_parent`). The entry itself is named,
/// never followed.
pub(crate) async fn jailed_remove_path(root: &str, raw: &str) -> Result<PathBuf, String> {
    let lexical = super::jail::lexical(root, raw)?;
    fence_owned_dirs(Path::new(root), Path::new(&lexical))?;
    let (root_canon, path) = super::jail::real_parent(Path::new(root), Path::new(&lexical)).await?;
    fence_owned_dirs(&root_canon, &path)?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// STATE's folder of certificate authorities is open to the readers for
    /// what it is meant to hold. A file there with a private key in it, as a
    /// seeded folder brought one, is refused as the rest of STATE is.
    #[test]
    fn a_private_key_in_the_folder_of_certificate_authorities_is_not_read() {
        let state = std::env::temp_dir().join(format!("brain-jail-key-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&state);
        for dir in ["ca-certificates/deeper", "seed-knowledge"] {
            std::fs::create_dir_all(state.join(dir)).unwrap();
        }
        let certificate = "-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n";
        let key = format!("-----BEGIN RSA {0} KEY-----\nAAAA\n-----END RSA {0} KEY-----\n", "PRIVATE");
        let write = |name: &str, text: String| std::fs::write(state.join(name), text).unwrap();
        write("ca-certificates/rootCA.pem", certificate.into());
        write("ca-certificates/rootCA-key.pem", key.clone());
        write("ca-certificates/both.pem", format!("{certificate}{key}"));
        write("ca-certificates/deeper/key", key.clone());
        // The label across the border of two reads, and nowhere else.
        write("ca-certificates/late.pem", format!("{}-----BEGIN RSA {} KEY-----\nAAAA\n", "x".repeat(KEY_LOOK_BYTES - 20), "PRIVATE"));
        write("seed-knowledge/about-keys.knowledge.json", key.clone());
        write("api_key", key);
        let refused = |name: &str| state_refusal(&state, &state.join(name));
        let with_a_key = Some("a private key in the folder of certificate authorities");
        for (name, says) in [
            ("ca-certificates", None),
            ("ca-certificates/rootCA.pem", None),
            ("ca-certificates/nothing-there.pem", None),
            ("ca-certificates/rootCA-key.pem", with_a_key),
            ("ca-certificates/both.pem", with_a_key),
            ("ca-certificates/deeper/key", with_a_key),
            ("ca-certificates/late.pem", with_a_key),
            ("seed-knowledge/about-keys.knowledge.json", None),
            ("api_key", Some("the operator's STATE partition")),
        ] {
            assert_eq!(refused(name), says, "{name}");
        }
        std::fs::remove_dir_all(&state).unwrap();
    }

    /// Any `.git` component is fenced; `.gitignore` and a repository's own
    /// path are not.
    #[test]
    fn the_fence_refuses_any_git_component() {
        for refused in ["/r/repo/.git/hooks/pre-commit", "/r/repo/.git", "/r/a/.git/config", ".git/x"] {
            let err = fence_git_dir(Path::new(refused)).unwrap_err();
            assert!(err.starts_with("Denied:") && err.contains(".git directory"), "{refused}: {err}");
        }
        for ok in ["/r/repo/.gitignore", "/r/repo/src/x", "/r/repo", "/r/.github/workflows/ci.yml"] {
            assert!(fence_git_dir(Path::new(ok)).is_ok(), "{ok}");
        }
    }

    /// The workspace `.ssh` directory is fenced, itself and everything under
    /// it; a `.ssh` inside a repository is not. The `.git` rule rides along.
    #[test]
    fn the_fence_refuses_the_workspace_ssh_directory_and_not_one_elsewhere() {
        let root = Path::new("/r");
        for refused in ["/r/.ssh", "/r/.ssh/config", "/r/.ssh/id_ed25519", "/r/.ssh/known_hosts"] {
            let err = fence_owned_dirs(root, Path::new(refused)).unwrap_err();
            assert!(err.starts_with("Denied:") && err.contains("SSH directory"), "{refused}: {err}");
        }
        for ok in ["/r/.sshx/config", "/r/repo/.ssh/config", "/r/notes/ssh.txt", "/r", "/r/.gitignore"] {
            assert!(fence_owned_dirs(root, Path::new(ok)).is_ok(), "{ok}");
        }
        let err = fence_owned_dirs(root, Path::new("/r/repo/.git/config")).unwrap_err();
        assert!(err.contains(".git directory"), "{err}");
    }

    /// `$HOME` is the workspace, so `~/.config/git` is where a git looks for
    /// its user's `attributes` and `ignore`; it is fenced like `.ssh`.
    /// `.config` itself and a `.config/git` inside a repository are not.
    #[test]
    fn the_fence_refuses_the_workspace_git_config_directory() {
        let root = Path::new("/r");
        for refused in ["/r/.config/git", "/r/.config/git/attributes", "/r/.config/git/ignore"] {
            let err = fence_owned_dirs(root, Path::new(refused)).unwrap_err();
            assert!(err.contains("git configuration directory"), "{refused}: {err}");
        }
        for ok in ["/r/.config", "/r/.config/other/x", "/r/repo/.config/git/attributes", "/r/.configx/git"] {
            assert!(fence_owned_dirs(root, Path::new(ok)).is_ok(), "{ok}");
        }
    }

    /// The lines of a source with their numbers, its test modules left out:
    /// one begins and ends in the first column.
    pub(super) fn code_of(source: &str) -> Vec<(usize, &str)> {
        let all: Vec<&str> = source.lines().collect();
        let (mut code, mut in_tests) = (Vec::new(), false);
        for (i, line) in all.iter().enumerate() {
            in_tests |= *line == "#[cfg(test)]" && all.get(i + 1).is_some_and(|next| next.trim_start_matches("pub(crate) ").starts_with("mod "));
            if !in_tests {
                code.push((i + 1, *line));
            }
            in_tests &= *line != "}";
        }
        code
    }

    /// The way to a directory follows no link, wherever on it one stands,
    /// and makes what is missing. What is done through the handle is done in
    /// that directory, whatever takes its name afterwards.
    #[test]
    fn a_directory_is_held_and_no_link_is_followed_on_the_way() {
        let (tmp, outside) = (TempDir::new("held"), TempDir::new("held-outside"));
        held_dir(&tmp.0.join("a/b/c")).unwrap();
        assert!(tmp.0.join("a/b/c").is_dir());
        std::fs::write(tmp.0.join("a/file"), "f").unwrap();
        link(&outside.0, &tmp.0.join("a/out"));
        for (dir, why) in [("a/out", "a/out is a link, and nothing is written"), ("a/out/deeper/still", "a/out is a link"), ("a/file/x", "a/file: Not a directory")] {
            let said = held_dir(&tmp.0.join(dir)).unwrap_err();
            assert!(said.contains(why), "{dir}: {said}");
        }
        assert!(held(&tmp.0.join("a/out/new.txt")).is_err());
        assert_eq!(std::fs::read_dir(&outside.0).unwrap().count(), 0);
        let place = held(&tmp.0.join("a/b/new.txt")).unwrap();
        std::fs::rename(tmp.0.join("a/b"), tmp.0.join("moved")).unwrap();
        link(&outside.0, &tmp.0.join("a/b"));
        std::fs::write(place.path(), "words").unwrap();
        assert!(tmp.0.join("moved/new.txt").exists());
        assert_eq!(std::fs::read_dir(&outside.0).unwrap().count(), 0);
        assert!(held_dir(Path::new("relative")).unwrap_err().contains("not an absolute path"));
        assert!(held(Path::new("/")).unwrap_err().contains("names no entry"));
    }

    /// What is done with an entry is done in the directory that was opened,
    /// wherever it is by now and whatever stands at the name it had: each
    /// change a [`Held`] makes, with a link in the directory's place.
    #[test]
    fn a_change_is_made_in_the_directory_that_was_opened() {
        use std::io::{Read, Seek, Write};
        let (tmp, outside) = (TempDir::new("opened"), TempDir::new("opened-outside"));
        let (was, is) = (tmp.0.join("d"), tmp.0.join("moved"));
        for dir in [&was, &outside.0] {
            std::fs::create_dir_all(dir.join("full/sub")).unwrap();
            std::fs::create_dir(dir.join("empty")).unwrap();
            for name in ["gone", "from", "log"] {
                std::fs::write(dir.join(name), name).unwrap();
            }
        }
        let at = |name: &str| held_there(&was.join(name)).unwrap();
        let [gone, from, log, new, made, a_link, empty, full] = ["gone", "from", "log", "new", "made", "link", "empty", "full"].map(at);
        std::fs::rename(&was, &is).unwrap();
        link(&outside.0, &was);

        gone.remove_file().unwrap();
        from.rename(&from.beside(|name| format!("{name}-to"))).unwrap();
        log.appended().unwrap().write_all(b" and more").unwrap();
        let mut file = new.new_file().unwrap();
        file.write_all(b"new").unwrap();
        file.rewind().unwrap();
        let mut back = String::new();
        file.read_to_string(&mut back).unwrap();
        assert_eq!(back, "new", "a new file is read back by its handle");
        assert_eq!(new.new_file().unwrap_err().kind(), std::io::ErrorKind::AlreadyExists);
        made.make_dir().unwrap();
        assert!(made.as_dir().is_ok());
        a_link.make_link(Path::new("made")).unwrap();
        assert!(a_link.as_dir().is_err() && a_link.appended().is_err(), "a link is not followed");
        empty.remove_dir().unwrap();
        full.remove_dir_all().unwrap();
        held_below(&made.as_dir().unwrap(), Path::new("made"), Path::new("below")).unwrap().make_dir().unwrap();

        let names = |dir: &Path| {
            let mut names: Vec<_> = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
            names.sort();
            names
        };
        assert_eq!(names(&is), ["from-to", "link", "log", "made", "new"]);
        assert_eq!(std::fs::read(is.join("log")).unwrap(), b"log and more");
        assert!(is.join("made/below").is_dir());
        assert_eq!(names(&outside.0), ["empty", "from", "full", "gone", "log"], "nothing changes where the link leads");
        assert_eq!(std::fs::read(outside.0.join("log")).unwrap(), b"log");
    }

    /// A directory that is gone is made again for something new alone.
    #[test]
    fn what_is_there_already_brings_no_directory_back() {
        let tmp = TempDir::new("gone");
        let entry = tmp.0.join("gone/deep/entry");
        let top = held_dir(&tmp.0).unwrap();
        for said in [held_there(&entry).unwrap_err(), held_for(&entry, true).unwrap_err(), held_below(&top, &tmp.0, Path::new("gone/deep/entry")).unwrap_err()] {
            assert!(said.contains("gone: No such file or directory"), "{said}");
        }
        assert!(!tmp.0.join("gone").exists());
        held_for(&entry, false).unwrap();
        assert!(tmp.0.join("gone/deep").is_dir());
    }

    /// The file tools, and what else writes into the workspace for an
    /// intelligence or its operator, change it by [`Held`]'s methods alone.
    /// git's own commands are the exception: they go by their paths. So do
    /// /ssh-keygen and the Guardian's build, in directories that are closed
    /// to the file tools.
    #[test]
    fn a_file_tool_changes_the_workspace_through_a_held_directory_alone() {
        const CHANGES: [&str; 15] = [
            "fs::rename(", "fs::remove_file(", "fs::remove_dir(", "fs::remove_dir_all(", "fs::symlink(", "fs::hard_link(", "fs::create_dir(",
            "fs::create_dir_all(", "fs::DirBuilder", "fs::set_permissions(", "fs::write(", "fs::copy(", "OpenOptions", "File::options", "File::create",
        ];
        for (file, source) in [
            ("engineering/files.rs", include_str!("engineering/files.rs")),
            ("file_patch.rs", include_str!("file_patch.rs")),
            ("file_copy.rs", include_str!("file_copy.rs")),
            ("guardian/save.rs", include_str!("../guardian/save.rs")),
            ("media/store.rs", include_str!("../media/store.rs")),
            ("media/text.rs", include_str!("../media/text.rs")),
            ("knowledge/removal.rs", include_str!("../knowledge/removal.rs")),
        ] {
            for (number, line) in code_of(source) {
                assert!(!CHANGES.iter().any(|change| line.contains(change)), "{file}:{number}: {line}");
            }
        }
    }

    /// The Guardian build tree holds the artifacts boot reconcile loads and
    /// the projects it builds; it is fenced like `.ssh`, itself and
    /// everything under it, and a `.guardian` inside a repository is not.
    #[test]
    fn the_fence_refuses_the_workspace_guardian_build_tree() {
        let root = Path::new("/r");
        for refused in [
            "/r/.guardian",
            "/r/.guardian/target/wasm32-unknown-unknown/release/web_search.wasm",
            "/r/.guardian/tools/x/.cargo/config.toml",
        ] {
            let err = fence_owned_dirs(root, Path::new(refused)).unwrap_err();
            assert!(err.starts_with("Denied:") && err.contains("Guardian build tree"), "{refused}: {err}");
        }
        for ok in ["/r/.guardianx/x", "/r/repo/.guardian/x", "/r/guardian/x"] {
            assert!(fence_owned_dirs(root, Path::new(ok)).is_ok(), "{ok}");
        }
    }

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(tag: &str) -> Self {
            static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let d = std::env::temp_dir().join(format!(
                "embra-jail-test-{}-{}-{}",
                tag,
                std::process::id(),
                SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            ));
            std::fs::create_dir_all(&d).unwrap();
            // Canonical, so the real paths compare component-wise on a
            // host whose temp directory is a symlink.
            TempDir(std::fs::canonicalize(&d).unwrap())
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn link(target: &Path, at: &Path) {
        std::os::unix::fs::symlink(target, at).unwrap();
    }

    #[test]
    fn the_jail_refuses_a_sibling_directory() {
        let root = "/embra/workspace";
        for bad in [
            "/embra/workspace-evil/secret",
            "/embra/workspaceAAA",
            "/embra/workspace2/x",
            "/embra",
            "/etc/passwd",
            "/",
        ] {
            let err = lexical(root, bad).unwrap_err();
            assert!(
                err.starts_with("Denied:") && err.contains("outside"),
                "{bad}: {err}"
            );
        }
        assert_eq!(lexical(root, "/embra/workspace").unwrap(), "/embra/workspace");
        assert_eq!(lexical(root, "/embra/workspace/").unwrap(), "/embra/workspace/");
        assert_eq!(lexical(root, "").unwrap(), "/embra/workspace");
        assert_eq!(lexical(root, "sub/x").unwrap(), "/embra/workspace/sub/x");
        assert_eq!(lexical(root, "./sub").unwrap(), "/embra/workspace/sub");
        assert!(lexical(root, "../x").unwrap_err().contains("'..'"));
        assert!(lexical(root, "/embra/workspace/../x").unwrap_err().contains("'..'"));
    }

    #[tokio::test]
    async fn real_follows_a_symlink_inside_and_refuses_one_that_leaves() {
        let root = TempDir::new("real");
        let outside = TempDir::new("real-outside");
        std::fs::create_dir(root.0.join("inside")).unwrap();
        link(&root.0.join("inside"), &root.0.join("in"));
        link(&outside.0, &root.0.join("esc"));

        let r = real(&root.0, &root.0.join("in/new/file.txt")).await.unwrap();
        assert_eq!(r.root, root.0);
        assert_eq!(r.ancestor, root.0.join("inside"));
        assert_eq!(r.path, root.0.join("inside/new/file.txt"));

        let err = real(&root.0, &root.0.join("esc/new/file.txt")).await.unwrap_err();
        assert!(err.starts_with("Denied:") && err.contains("outside"), "{err}");
        assert!(
            err.contains(&outside.0.display().to_string()),
            "the refusal names the real path: {err}"
        );
        assert!(!outside.0.join("new").exists(), "nothing created outside");
    }

    #[tokio::test]
    async fn real_of_an_existing_target_is_the_target() {
        let root = TempDir::new("exists");
        let f = root.0.join("f.txt");
        std::fs::write(&f, b"x").unwrap();
        let r = real(&root.0, &f).await.unwrap();
        assert_eq!(r.path, f);
        assert_eq!(r.ancestor, f);
        assert!(!r.path.to_str().unwrap().ends_with('/'), "no trailing separator");
        let r = real(&root.0, &root.0).await.unwrap();
        assert_eq!(r.path, root.0);
    }

    #[tokio::test]
    async fn real_refuses_a_dangling_link() {
        let root = TempDir::new("dangling");
        link(&root.0.join("nowhere"), &root.0.join("dangling"));
        let err = real(&root.0, &root.0.join("dangling")).await.unwrap_err();
        assert!(err.starts_with("Denied:") && err.contains("dangling"), "{err}");
        let err = real(&root.0, &root.0.join("dangling/x")).await.unwrap_err();
        assert!(err.contains("dangling"), "{err}");
        assert!(!root.0.join("nowhere").exists());
    }

    #[tokio::test]
    async fn real_parent_keeps_a_link_as_named() {
        let root = TempDir::new("parent");
        let outside = TempDir::new("parent-outside");
        let sentinel = outside.0.join("sentinel.txt");
        std::fs::write(&sentinel, b"keep").unwrap();
        let l = root.0.join("link");
        link(&sentinel, &l);

        // `real` follows the link to the outside and refuses.
        assert!(real(&root.0, &l).await.unwrap_err().contains("outside"));
        // `real_parent` names the link itself.
        assert_eq!(real_parent(&root.0, &l).await.unwrap().1, l);
        // A link in the parent chain that leaves is still refused.
        link(&outside.0, &root.0.join("esc"));
        let err = real_parent(&root.0, &root.0.join("esc/sentinel.txt")).await.unwrap_err();
        assert!(err.contains("outside"), "{err}");
        // The root itself is never removed or moved.
        let err = real_parent(&root.0, &root.0).await.unwrap_err();
        assert!(err.contains("root"), "{err}");
    }

    #[test]
    fn within_is_component_wise() {
        let root = Path::new("/embra/workspace");
        assert!(within(Path::new("/embra/workspace/x"), root));
        assert!(within(Path::new("/embra/workspace"), root));
        assert!(!within(Path::new("/embra/workspace-evil/x"), root));
        assert!(!within(Path::new("/embra"), root));
    }
}

#[cfg(test)]
mod read_tests {
    use super::*;

    /// The workspace's other name is the directory embrad binds: the two
    /// constants are the two paths of that mount, and a path under the one
    /// is read by its name under the other.
    #[test]
    fn the_workspaces_name_on_data_is_the_directory_embrad_binds() {
        let mount = include_str!("../../../embrad/src/mount.rs");
        assert!(mount.contains(&format!("let workspace_data = \"{WORKSPACE_ON_DATA}\";")), "embrad binds another directory");
        assert!(mount.contains(&format!("let workspace_mount = \"{WORKSPACE_ROOT}\";")), "embrad binds it at another path");
        assert_eq!(by_its_workspace_name(Path::new("/embra/data/workspace/a/b")).as_ref(), Path::new("/embra/workspace/a/b"));
        assert_eq!(by_its_workspace_name(Path::new("/embra/data/workspacex/a")).as_ref(), Path::new("/embra/data/workspacex/a"));
        assert_eq!(by_its_workspace_name(Path::new("/embra/workspace/a")).as_ref(), Path::new("/embra/workspace/a"));
    }

    #[test]
    fn the_readers_refuse_the_state_partition_the_database_and_proc() {
        for (path, reason) in [
            ("/proc", "the process tables"),
            ("/proc/1/cmdline", "the process tables"),
            ("/proc/1/environ", "the process tables"),
            ("/embra/state", "the operator's STATE partition"),
            ("/embra/state/api_key", "the operator's STATE partition"),
            ("/embra/state/api_key_anthropic", "the operator's STATE partition"),
            ("/embra/state/github_token", "the operator's STATE partition"),
            ("/embra/state/soul.sha256", "the operator's STATE partition"),
            ("/embra/state/pki/ca.key", "the operator's STATE partition"),
            ("/embra/state/halt_reason/x", "the operator's STATE partition"),
            ("/embra/data/wardsondb", "the database files"),
            ("/embra/data/wardsondb/fjall/journal", "the database files"),
            ("/run/embra/keys", "the services' keys"),
            ("/run/embra/keys/model-server.key", "the services' keys"),
            ("/run/embra/trust", "the services' tokens"),
            ("/run/embra/trust/embra-web.token", "the services' tokens"),
            ("/run/embra/trust/ca.crt", "the services' tokens"),
            ("/embra/data/backups", "the backups on DATA (they carry the operator's STATE)"),
            ("/embra/data/backups/2026-11-05_101200_manual/backup.tar.gz", "the backups on DATA (they carry the operator's STATE)"),
            ("/embra/data/swarm", "the swarm service's own files (swarm_status shows the epoch)"),
            ("/embra/data/swarm/3f9a1c2e77b00102030405060708090a/log/1.log", "the swarm service's own files (swarm_status shows the epoch)"),
            ("/embra/data/qnm", "the QNM service's own files (system_status says how the service stands)"),
            ("/embra/data/qnm/3f9a1c2e77b00102030405060708090a3f9a1c2e77b00102030405060708090a/replay.ring", "the QNM service's own files (system_status says how the service stands)"),
            ("/embra/data/ledger", "the ledger's database's own files"),
            ("/embra/data/ledger/fjall/journal", "the ledger's database's own files"),
            ("/run/embra/ledger", "the ledger's database's keys"),
            ("/run/embra/ledger/api.key", "the ledger's database's keys"),
            ("/run/embra/ledger/server.key", "the ledger's database's keys"),
            ("/embra/workspace/.ssh/id_ed25519", "the workspace SSH key"),
            // The same file by its name on DATA: the workspace is a bind mount.
            ("/embra/data/workspace/.ssh/id_ed25519", "the workspace SSH key"),
            ("/embra/state/network/wifi", "the operator's STATE partition"),
            ("/embra/state/web-console", "the operator's STATE partition"),
            ("/embra/state/web-console/token", "the operator's STATE partition"),
            ("/embra/state/console-login", "the operator's STATE partition"),
            ("/embra/state/console-login/record", "the operator's STATE partition"),
            ("/embra/ephemeral/net/secret", "the Wi-Fi passphrases"),
            ("/embra/ephemeral/net/secret/wlan0.conf", "the Wi-Fi passphrases"),
            ("/embra/ephemeral/embra-kiosk.log", "the display console's own files (its log and its profile carry the web console's access token)"),
            ("/embra/ephemeral/embra-kiosk.log.prev", "the display console's own files (its log and its profile carry the web console's access token)"),
            ("/embra/ephemeral/kiosk", "the display console's own files (its log and its profile carry the web console's access token)"),
            ("/embra/ephemeral/kiosk/data/wpe/storage/x", "the display console's own files (its log and its profile carry the web console's access token)"),
            // The swarm service's log holds words of other machines: system_logs
            // returns it with their control markup noted over.
            (embra_boot::swarm::LOG_PATH, "the swarm service's log, which holds words of other machines as they were written (system_logs with service embra-swarmd returns it)"),
            ("/embra/ephemeral/embra-swarmd.log.prev", "the swarm service's log, which holds words of other machines as they were written (system_logs with service embra-swarmd returns it)"),
        ] {
            assert_eq!(read_denied(Path::new(path)), Some(reason), "{path}");
        }
        for path in [
            "/etc/hostname",
            "/var/log/embra-brain.log",
            "/embra/workspace/notes.txt",
            "/embra/workspace/.ssh/id_ed25519.pub",
            "/embra/workspace/.ssh",
            "/embra/data/workspace/.ssh/id_ed25519.pub",
            "/embra/data/workspace/notes.txt",
            "/embra/data/workspace",
            "/embra/data/other",
            "/embra/state/ca-certificates/internal.crt",
            "/embra/state/seed-knowledge/pack.json",
            "/embra/state/imported-intelligence/meridian.graph.json",
            "/embra/state/models/m/model.onnx",
            "/embra/state/halt_reason",
            "/embra/state/timezone",
            "/embra/state/api_provider",
            "/embra/state/guardian_declined",
            "/embra/statex/api_key",
            "/procx",
            // The other services' logs stay readable, and names that only begin like the display console's.
            "/embra/ephemeral/embrad.log",
            "/embra/ephemeral/embra-web.log",
            "/embra/ephemeral/embra-brain.log.prev",
            "/embra/ephemeral/embra-kiosk.log.prev2",
            "/embra/ephemeral/embra-kiosk.logs",
            "/embra/ephemeral/embra-swarmd.logs",
            "/embra/ephemeral/wardsondb-ledger.log",
            "/embra/ephemeral/kiosk-notes",
            "/embra/ephemeral",
        ] {
            assert_eq!(read_denied(Path::new(path)), None, "{path}");
        }
    }

    #[tokio::test]
    async fn a_read_of_proc_is_refused_end_to_end_and_a_missing_path_is_not_found() {
        // `/proc/self` canonicalizes to `/proc/<pid>` on every Linux host.
        let err = readable("/proc/self/environ").await.unwrap_err();
        assert!(matches!(&err, ReadRefusal::Denied(m) if m.contains("the process tables")), "{err}");
        assert!(err.to_string().starts_with("Denied: /proc/self/environ is the process tables"), "{err}");
        let err = readable("/definitely/not/here").await.unwrap_err();
        assert!(matches!(&err, ReadRefusal::NotFound(p) if p == Path::new("/definitely/not/here")), "{err}");
        assert_eq!(err.to_string(), "File not found: /definitely/not/here");
        let err = readable("relative/not/here").await.unwrap_err();
        assert_eq!(err.to_string(), "File not found: /embra/workspace/relative/not/here");
    }

    /// A refusal is no existence oracle: a path under a refused place is
    /// refused the same way whether or not the file is there (the dev
    /// host has no `/embra/state` at all).
    #[tokio::test]
    async fn a_missing_file_under_a_refused_place_is_refused_not_reported_missing() {
        for path in ["/embra/state/api_key_gemini", "/embra/state/no-such-file", "/embra/data/wardsondb/x", "/embra/ephemeral/embra-kiosk.log", "/embra/ephemeral/embra-kiosk.log.prev", "/embra/ephemeral/kiosk/data/x"] {
            let err = readable(path).await.unwrap_err();
            assert!(matches!(&err, ReadRefusal::Denied(_)), "{path}: {err}");
            assert!(!err.to_string().contains("not found"), "{path}: {err}");
        }
        // A readable STATE file that is absent is "not found", as before.
        let err = readable("/embra/state/halt_reason").await.unwrap_err();
        assert!(matches!(&err, ReadRefusal::NotFound(_)), "{err}");
    }

    /// Between the look at a path and the open by it another dispatch can
    /// put a link where a directory stood. What is read is held to the rule
    /// by where its handle leads, and to its size and kind by the handle.
    #[tokio::test]
    async fn a_file_is_held_to_the_read_rule_by_where_its_handle_leads() {
        let dir = std::env::temp_dir().join(format!("embra-read-handle-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let good = dir.join("notes.txt");
        std::fs::write(&good, b"words").unwrap();
        assert_eq!(read_whole(&good, 1024).await.unwrap(), b"words");
        assert_eq!(read_whole(&good, 5).await.unwrap(), b"words");
        // This path passed the look, and leads to a refused place by the
        // time it is opened.
        let moved = dir.join("moved.txt");
        std::os::unix::fs::symlink("/proc/self/status", &moved).unwrap();
        assert!(read_denied(&moved).is_none(), "the path itself says nothing");
        let why = read_whole(&moved, 1 << 20).await.unwrap_err();
        assert!(why.starts_with("Denied: ") && why.contains("the process tables") && why.contains("nothing is read"), "{why}");
        assert!(opened(&std::fs::File::open(&moved).unwrap()).is_err());
        assert!(opened(&std::fs::File::open(&good).unwrap()).is_ok());
        let why = read_whole(&dir, 1024).await.unwrap_err();
        assert!(why.contains("is not a file"), "{why}");
        let why = read_whole(&good, 4).await.unwrap_err();
        assert!(why.contains("is 5 bytes; the limit is 4 bytes"), "{why}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Every reader under the read rule asks it of the handle it reads
    /// from: an open is followed by `opened`, a whole file is read by
    /// `read_whole`, and a directory is listed through its handle.
    #[test]
    fn every_reader_asks_where_its_handle_leads() {
        for (file, source, opens) in [
            ("engineering/files.rs", include_str!("engineering/files.rs"), 2),
            ("document_read.rs", include_str!("document_read.rs"), 1),
            ("file_copy.rs", include_str!("file_copy.rs"), 3),
            ("media.rs", include_str!("media.rs"), 0),
            ("native.rs", include_str!("native.rs"), 0),
            ("media/store.rs", include_str!("../media/store.rs"), 0),
            ("media/text.rs", include_str!("../media/text.rs"), 3),
            ("media/offer.rs", include_str!("../media/offer.rs"), 1),
            ("ca/fetch.rs", include_str!("../ca/fetch.rs"), 0),
            ("grpc_service/mod.rs", include_str!("../grpc_service/mod.rs"), 0),
            ("knowledge/tools.rs", include_str!("../knowledge/tools.rs"), 1),
            ("guardian.rs", include_str!("guardian.rs"), 0),
            ("file_patch.rs", include_str!("file_patch.rs"), 0),
        ] {
            let lines = super::tests::code_of(source);
            let mut found = 0;
            for (at, (number, line)) in lines.iter().enumerate() {
                if line.contains("File::open(") {
                    found += 1;
                    let asked = |next: &str| next.contains("opened(&") || next.contains("opened_in(&");
                    assert!(lines[at..].iter().take(8).any(|(_, next)| asked(next)), "{file}:{number}: {line}");
                }
                assert!(!["fs::read(", "fs::read_to_string("].iter().any(|read| line.contains(read)), "{file}:{number}: {line}");
                let listed = ["engineering/files.rs", "file_copy.rs"].contains(&file) && line.contains("fs::read_dir(");
                assert!(!listed || line.contains("through(&dir)"), "{file}:{number}: {line}");
            }
            assert_eq!(found, opens, "{file}");
        }
    }

    #[tokio::test]
    async fn a_symlink_into_a_refused_place_is_refused_by_its_real_path() {
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "embra-read-jail-test-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let link = dir.join("innocent.txt");
        std::os::unix::fs::symlink("/proc/self/environ", &link).unwrap();
        let err = readable(link.to_str().unwrap()).await.unwrap_err();
        let msg = err.to_string();
        assert!(msg.starts_with("Denied:") && msg.contains("real path /proc/"), "{msg}");
        let plain = dir.join("plain.txt");
        std::fs::write(&plain, "x").unwrap();
        assert_eq!(readable(plain.to_str().unwrap()).await.unwrap(), std::fs::canonicalize(&plain).unwrap());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
