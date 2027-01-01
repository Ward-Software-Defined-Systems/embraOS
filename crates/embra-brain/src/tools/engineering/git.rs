//! The local git tools (`git_*`) and the auth helpers they share with the
//! GitHub and GitLab tools: the token rewrites and the host normalizer.

use embra_tool_macro::embra_tool;
use embra_tools_core::DispatchError;
use schemars::JsonSchema;
use serde::Deserialize;

use std::path::Path;

use tracing::{info, warn};

use crate::db::WardsonDbClient;
use crate::tools::jail::{self, jailed_write_path, resolve_in, WORKSPACE_ROOT};
use crate::tools::registry::DispatchContext;
use crate::tools::security::{SSH_KEY_PATH, SSH_KNOWN_HOSTS};
use crate::tools::subprocess;

/// Where the brain keeps git's global configuration: under STATE, which the
/// tools cannot write. `$HOME` stays the workspace for ssh, but git never
/// reads the workspace's `.gitconfig`, which the model can write.
pub(crate) const GIT_CONFIG_DIR: &str = "/embra/state/git";
/// The global configuration file (`GIT_CONFIG_GLOBAL`): the operator's
/// identity from `/git-setup` and the defaults the brain writes at startup.
pub(crate) const GIT_CONFIG_GLOBAL: &str = "/embra/state/git/config";
/// An empty directory, pinned as `core.hooksPath` above any repository's own
/// configuration, so a hook a repository carries never runs. git looks in it
/// for the user's attributes and ignore rules as well (`XDG_CONFIG_HOME`),
/// and finds none.
pub(crate) const GIT_HOOKS_DIR: &str = "/embra/state/git/hooks";
/// The transports git may speak: no `ext::` (a command), no `file://` and
/// no local path (the rest of the filesystem into the workspace).
const GIT_ALLOW_PROTOCOL: &str = "https:http:ssh:git";

/// The ssh git runs for an `ssh://` or scp-form remote (`GIT_SSH_COMMAND`):
/// no client configuration file (`-F /dev/null`; the one under the
/// workspace would be the model's, and a configuration can name a command
/// for ssh to run), the workspace key pair and known-hosts file named
/// explicitly, the host-key policy of the ssh tools, and no prompt.
pub(crate) fn git_ssh_command() -> String {
    format!(
        "ssh -F /dev/null -i {SSH_KEY_PATH} -o UserKnownHostsFile={SSH_KNOWN_HOSTS} -o StrictHostKeyChecking=accept-new -o BatchMode=yes"
    )
}
/// Where `/git-setup` wrote before the configuration moved under STATE.
/// Its identity is adopted once; the file is never read again.
const LEGACY_GIT_CONFIG: &str = "/embra/workspace/.gitconfig";

/// Every git the brain runs. The child is killed with its future
/// (`subprocess`); git reads no system configuration, only the global
/// file under STATE, and nothing of the workspace's `~/.config/git`; the
/// hooks directory is pinned through the configuration environment, which
/// outranks a repository's own config; nothing prompts; only the network
/// transports are allowed; and the ssh it runs is [`git_ssh_command`].
pub(crate) fn git_command() -> tokio::process::Command {
    git_command_for(Path::new(GIT_CONFIG_GLOBAL), Path::new(GIT_HOOKS_DIR), &[])
}

/// One git run, both streams decoded. The tools classify the status and
/// pick the stream themselves; what they share is the spawn, the decode and
/// the one sentence for a git that could not start.
#[derive(Debug)]
struct GitRun {
    status: std::process::ExitStatus,
    stdout: String,
    stderr: String,
}

impl GitRun {
    /// What a failed git said, trimmed.
    fn failure(&self) -> &str {
        self.stderr.trim()
    }

    /// What git reported, trimmed: stdout, or stderr when stdout is empty
    /// (push, checkout and merge write their report to stderr).
    fn report(&self) -> &str {
        let out = self.stdout.trim();
        if out.is_empty() { self.stderr.trim() } else { out }
    }
}

/// Runs a built git command and decodes both streams. A git that could not
/// be started is `Failed to run <what>: <error>`, `what` being `git` or the
/// subcommand a tool names (`git clone`, `git merge-base`).
async fn run_git(cmd: &mut tokio::process::Command, what: &str) -> Result<GitRun, String> {
    match cmd.output().await {
        Ok(out) => Ok(GitRun {
            status: out.status,
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        }),
        Err(e) => Err(format!("Failed to run {what}: {e}")),
    }
}

/// The budget of a git that talks to a remote (`clone`, `fetch`, `pull`,
/// `push`): a hung transport ends here, not at the dispatcher's ten-minute
/// backstop, which would hold the dispatcher for the whole of it.
const GIT_NETWORK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

/// [`run_git`] under a budget: past it the child is killed with the future
/// (`kill_on_drop`) and the tool answers `<verb> timed out after N seconds`.
async fn run_git_within(
    limit: std::time::Duration,
    cmd: &mut tokio::process::Command,
    what: &str,
    verb: &str,
) -> Result<GitRun, String> {
    match tokio::time::timeout(limit, run_git(cmd, what)).await {
        Ok(run) => run,
        Err(_) => Err(format!("{verb} timed out after {} seconds", limit.as_secs())),
    }
}

/// The directory a git tool runs in: the lexical jail, then the canonical
/// check of what exists (`jail::real`), the writers' rule. A workspace link
/// to a repository outside it is refused before git runs: the hooks are
/// pinned, but a `.git/config` outside the workspace is not the operator's
/// to run git against (the verification of 2026-10-24).
async fn git_dir(path: &str) -> Result<String, String> {
    git_dir_in(WORKSPACE_ROOT, path).await
}

/// [`git_dir`] against any root, for a test under a temporary directory.
async fn git_dir_in(root: &str, path: &str) -> Result<String, String> {
    Ok(real_dir_in(root, path).await?.path.display().to_string())
}

/// The directory of [`git_dir_in`] with the canonical root it is under.
async fn real_dir_in(root: &str, path: &str) -> Result<jail::Real, String> {
    let lexical = resolve_in(root, path)?;
    jail::real(Path::new(root), Path::new(&lexical)).await
}

/// [`git_command`] with configuration pairs for one call, the token
/// rewrites of [`git_auth_config`] among them. They travel as
/// `GIT_CONFIG_KEY_n`/`GIT_CONFIG_VALUE_n` in the environment, never as
/// `-c` arguments, so a token is not on the command line.
pub(crate) fn git_command_with(config: &[(String, String)]) -> tokio::process::Command {
    git_command_for(Path::new(GIT_CONFIG_GLOBAL), Path::new(GIT_HOOKS_DIR), config)
}

/// The variables git takes an identity from beside its configuration.
const GIT_IDENTITY_ENV: [&str; 5] = ["EMAIL", "GIT_AUTHOR_NAME", "GIT_AUTHOR_EMAIL", "GIT_COMMITTER_NAME", "GIT_COMMITTER_EMAIL"];

/// The builder behind the two above, with the files as parameters so a
/// test runs it under a temporary directory.
fn git_command_for(global: &Path, hooks: &Path, config: &[(String, String)]) -> tokio::process::Command {
    let mut cmd = subprocess("git");
    // An identity comes from the configuration alone, never from the
    // environment the brain was started with.
    for given in GIT_IDENTITY_ENV {
        cmd.env_remove(given);
    }
    cmd.env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", global)
        // `HOME` is the workspace, and git would read attributes and ignore
        // rules from its `.config/git`: a clone or a move can put a whole
        // `.config` there, past the writers' fence on that directory.
        .env("XDG_CONFIG_HOME", hooks)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_ALLOW_PROTOCOL", GIT_ALLOW_PROTOCOL)
        .env("GIT_SSH_COMMAND", git_ssh_command());
    let mut pairs: Vec<(String, String)> =
        vec![("core.hooksPath".to_string(), hooks.to_string_lossy().into_owned())];
    pairs.extend(config.iter().cloned());
    // git takes its identity from the configuration alone, the operator's
    // through `/git-setup`, and never makes one up from the host's name;
    // last, so that no pair of a call's stands over it.
    pairs.push(("user.useConfigOnly".to_string(), "true".to_string()));
    // A directory with a repository's layout that is not a `.git` is no
    // repository: a clone can hold one among its files, and git would take
    // it for one and start the program its configuration names. The writers'
    // fence keeps everybody but git out of a `.git` itself.
    pairs.push(("safe.bareRepository".to_string(), "explicit".to_string()));
    cmd.env("GIT_CONFIG_COUNT", pairs.len().to_string());
    for (i, (key, value)) in pairs.iter().enumerate() {
        cmd.env(format!("GIT_CONFIG_KEY_{i}"), key).env(format!("GIT_CONFIG_VALUE_{i}"), value);
    }
    cmd
}

/// The operator's identity from `/git-setup`: both keys written to the
/// global file under STATE, live for the next git. A failed write is an
/// error naming the key; nothing is reported written that was not.
pub(crate) async fn set_identity(name: &str, email: &str) -> Result<(), String> {
    set_identity_in(Path::new(GIT_CONFIG_GLOBAL), Path::new(GIT_HOOKS_DIR), name, email).await
}

/// [`set_identity`] against the given files, for a test.
async fn set_identity_in(global: &Path, hooks: &Path, name: &str, email: &str) -> Result<(), String> {
    for (key, value) in [("user.name", name), ("user.email", email)] {
        let out = git_command_for(global, hooks, &[])
            .args(["config", "--global", key, value])
            .output()
            .await
            .map_err(|e| format!("{key}: {e}"))?;
        if !out.status.success() {
            return Err(format!("{key}: {}", String::from_utf8_lossy(&out.stderr).trim()));
        }
    }
    Ok(())
}

/// The identity git resolves from the global file (`user.name`,
/// `user.email`), each empty when unset or when the file does not exist
/// yet. An unreadable file is an error.
pub(crate) async fn identity() -> Result<(String, String), String> {
    identity_in(Path::new(GIT_CONFIG_GLOBAL), Path::new(GIT_HOOKS_DIR)).await
}

/// [`identity`] against the given files, for a test.
async fn identity_in(global: &Path, hooks: &Path) -> Result<(String, String), String> {
    if !global.exists() {
        return Ok((String::new(), String::new()));
    }
    let mut values = Vec::with_capacity(2);
    for key in ["user.name", "user.email"] {
        let out = git_command_for(global, hooks, &[])
            .args(["config", "--global", "--get", key])
            .output()
            .await
            .map_err(|e| format!("{key}: {e}"))?;
        // Exit status 1 is "unset"; anything else is an error.
        if !out.status.success() && out.status.code() != Some(1) {
            return Err(format!("{key}: {}", String::from_utf8_lossy(&out.stderr).trim()));
        }
        values.push(String::from_utf8_lossy(&out.stdout).trim().to_string());
    }
    let email = values.pop().unwrap_or_default();
    let name = values.pop().unwrap_or_default();
    Ok((name, email))
}

/// Startup: the configuration directory and the empty hooks directory are
/// created, the operator's identity is adopted from the workspace
/// `.gitconfig` the first time (a sealed instance set it with `/git-setup`
/// before the move), and the defaults are written. Nothing here is fatal.
pub(crate) async fn prepare_git_config() {
    prepare_git_config_in(Path::new(GIT_CONFIG_DIR), Path::new(LEGACY_GIT_CONFIG)).await;
}

/// [`prepare_git_config`] under a directory, for a test.
async fn prepare_git_config_in(dir: &Path, legacy: &Path) {
    let global = dir.join("config");
    let hooks = dir.join("hooks");
    if let Err(e) = tokio::fs::create_dir_all(&hooks).await {
        warn!("git configuration directory {} not created: {e}", dir.display());
        return;
    }
    let git = |config: &[(String, String)]| git_command_for(&global, &hooks, config);
    if !global.exists() && legacy.exists() {
        for key in ["user.name", "user.email"] {
            let read = git(&[])
                .args(["config", "-f"])
                .arg(legacy)
                .args(["--get", key])
                .output()
                .await;
            if let Ok(out) = read
                && out.status.success()
            {
                let value = String::from_utf8_lossy(&out.stdout).trim().to_string();
                if !value.is_empty() {
                    let _ = git(&[]).args(["config", "--global", key, &value]).output().await;
                }
            }
        }
        info!("git identity adopted from {} into {}", legacy.display(), global.display());
    }
    for (key, value) in [("safe.directory", "*"), ("push.autoSetupRemote", "true")] {
        if let Err(e) = git(&[]).args(["config", "--global", key, value]).output().await {
            warn!("git config {key} not written: {e}");
        }
    }
}

/// A token the model supplies as a positional (a branch, a ref, a file):
/// one that begins with `-` would be read by git as an option, so it is
/// refused before git runs.
fn positional<'a>(token: &'a str, what: &str) -> Result<&'a str, String> {
    if token.starts_with('-') {
        return Err(format!(
            "Denied: {what} '{token}' begins with '-', which git would read as an option"
        ));
    }
    Ok(token)
}

/// A URL `git_clone` accepts: `https://`, `http://`, `ssh://`, `git://`, or
/// the scp form `[user@]host:path` (the path absolute or relative to the
/// account's home, as git reads it). Refused before git runs: a token that
/// begins with `-` (an option), a remote-helper transport (`ext::` runs a
/// command; any `name::`), `file://` and a local path (the rest of the
/// filesystem into the workspace), and a user, host or port in the URL's
/// authority that begins with `-` ([`option_shaped_authority`]).
/// `GIT_ALLOW_PROTOCOL` on the command is the second line.
pub(crate) fn validate_clone_url(url: &str) -> Result<(), String> {
    if url.starts_with('-') {
        return Err(format!("Denied: '{url}' begins with '-', which git would read as an option"));
    }
    if let Some((helper, _)) = url.split_once("::")
        && !helper.contains('/')
        && !helper.contains(':')
    {
        return Err(format!(
            "Denied: '{url}' names the remote helper '{helper}::'; git_clone takes https://, http://, ssh://, git:// or user@host:path"
        ));
    }
    let lower = url.to_ascii_lowercase();
    if lower.starts_with("file:") {
        return Err(format!("Denied: '{url}' is a file:// URL; the filesystem is not a clone source"));
    }
    if url.starts_with('/') || url.starts_with('.') || url.starts_with('~') {
        return Err(format!("Denied: '{url}' is a local path; the filesystem is not a clone source"));
    }
    if let Some(scheme) = ["https://", "http://", "ssh://", "git://"].iter().find(|s| lower.starts_with(*s)) {
        let authority = url[scheme.len()..].split('/').next().unwrap_or("");
        return option_shaped_authority(url, authority, true);
    }
    // The scp form: a colon before the first slash, after a host. The path
    // after it may be absolute (`host:/srv/repo.git`): git hands it to ssh
    // on the remote, where it names nothing of this filesystem.
    if let Some(colon) = url.find(':')
        && colon > 0
        && !url[..colon].contains('/')
    {
        return option_shaped_authority(url, &url[..colon], false);
    }
    Err(format!(
        "Denied: '{url}' is not a git URL the clone tool accepts (https://, http://, ssh://, git://, or user@host:path)"
    ))
}

/// The user, host and port of a URL's authority (`user@host:port`; the scp
/// form's `user@host` carries no port), each refused when it begins with
/// `-`: git hands the user and the host to ssh, which would read them as
/// options. Git refuses these itself ("strange hostname"); the tool
/// refuses them first, so the guarantee is the OS's and not the installed
/// binary's. An IPv6 literal in brackets is split at its closing bracket.
/// A `%` anywhere in the three is refused as well: git decodes a
/// percent-encoded authority before its own checks, so `%2D` would reach
/// it as `-` past this one (Embra #27; an IPv6 zone id, `%25eth0`, is
/// refused with it).
fn option_shaped_authority(url: &str, authority: &str, with_port: bool) -> Result<(), String> {
    let (user, hostport) = match authority.rsplit_once('@') {
        Some((user, hostport)) => (Some(user), hostport),
        None => (None, authority),
    };
    let (host, port) = if !with_port {
        (hostport, None)
    } else if let Some(bracketed) = hostport.strip_prefix('[') {
        match bracketed.split_once(']') {
            Some((host, rest)) => (host, rest.strip_prefix(':')),
            None => (hostport, None),
        }
    } else {
        match hostport.rsplit_once(':') {
            Some((host, port)) => (host, Some(port)),
            None => (hostport, None),
        }
    };
    for (what, value) in [("user", user), ("host", Some(host)), ("port", port)] {
        if let Some(value) = value
            && value.starts_with('-')
        {
            return Err(format!(
                "Denied: '{url}' names the {what} '{value}', which begins with '-' and would be read as an option"
            ));
        }
        if let Some(value) = value
            && value.contains('%')
        {
            return Err(format!(
                "Denied: '{url}' percent-encodes its {what} '{value}'; git decodes it before its own checks, so write it as it is"
            ));
        }
    }
    Ok(())
}

/// The remote of a fetch: a name (`origin`), a positional; or a URL, which
/// takes the clone tool's validator, the authority check included, so an
/// option-shaped host in `ssh://-oProxyCommand=…/r` is refused by the OS
/// and not by git's own "strange hostname" line (Embra #27: `positional`
/// alone read the URL as a token that begins with `s`). URL-shaped is a
/// scheme (`://`) or the scp form, a `:` before any `/`.
fn fetch_remote(remote: &str) -> Result<&str, String> {
    let scp_form = remote.find(':').is_some_and(|c| c > 0 && !remote[..c].contains('/'));
    if remote.contains("://") || scp_form {
        validate_clone_url(remote)?;
        Ok(remote)
    } else {
        positional(remote, "remote")
    }
}

/// The flags `git_log` passes on, by name: how a commit is shown and which
/// commits are listed, and nothing that names a file to write (`--output`
/// would write anywhere git runs).
const GIT_LOG_FLAGS: &[&str] = &[
    "oneline", "graph", "stat", "decorate", "no-merges", "merges", "reverse", "all", "first-parent", "name-only", "name-status", "patch",
];
/// The flags among them that choose which commits are listed, which
/// `git rev-list` takes as `git log` does.
const GIT_LOG_LIMITS: &[&str] = &["no-merges", "merges", "all", "first-parent"];
/// How many commits `git_log` lists when it is not told.
const GIT_LOG_COUNT: u32 = 20;

/// The arguments after `log`, or after `rev-list` for `listing` (the
/// commits alone, one more than the count, to tell whether the count cut
/// the list). Each value is one argument, so a value with spaces reaches
/// git whole (`--grep=the docs`); a flag is one of [`GIT_LOG_FLAGS`] by
/// name; the paths go after `--`, so one no longer in the tree is named
/// too. Any other flag, a count of 0, and a revision or a path that begins
/// with `-` are refused before git runs. A value that is empty or blank was
/// not given: git lists nothing after `--since=` and prints nothing for
/// `--format=`, which reads as a repository without commits.
fn git_log_argv(q: &GitLogArgs, listing: bool) -> Result<Vec<String>, String> {
    let count = q.count.unwrap_or(GIT_LOG_COUNT);
    if count == 0 {
        return Err("Denied: git_log's count is 1 or more.".to_string());
    }
    let given = |value: &Option<String>| value.clone().filter(|value| !value.trim().is_empty());
    let mut argv = Vec::new();
    if !listing {
        argv.push(given(&q.format).map_or_else(|| "--oneline".to_string(), |format| format!("--format={format}")));
    }
    argv.push(format!("--max-count={}", if listing { count.saturating_add(1) } else { count }));
    if let Some(skip) = q.skip {
        argv.push(format!("--skip={skip}"));
    }
    for (flag, value) in [("--author=", &q.author), ("--grep=", &q.grep), ("--since=", &q.since), ("--until=", &q.until)] {
        if let Some(value) = given(value) {
            argv.push(format!("{flag}{value}"));
        }
    }
    for flag in q.flags.iter().flatten() {
        let name = match flag.trim().trim_start_matches('-') {
            "p" => "patch",
            name => name,
        };
        if !GIT_LOG_FLAGS.contains(&name) {
            return Err(format!("Denied: git_log does not pass the flag \"{}\" to git. flags takes {}.", flag.trim(), GIT_LOG_FLAGS.join(", ")));
        }
        if !listing || GIT_LOG_LIMITS.contains(&name) {
            argv.push(format!("--{name}"));
        }
    }
    match q.revision.as_deref().map(str::trim).filter(|revision| !revision.is_empty()) {
        Some(revision) => argv.push(positional(revision, "revision")?.to_string()),
        None if listing => argv.push("HEAD".to_string()),
        None => {}
    }
    argv.push("--".to_string());
    for path in q.paths.iter().flatten().filter(|path| !path.trim().is_empty()) {
        argv.push(positional(path, "path")?.to_string());
    }
    Ok(argv)
}

/// Resolve `base` to a ref usable by `merge-base --is-ancestor`. Prefers the
/// local branch (`<base>`); falls back to `origin/<base>` if the local copy
/// is missing. Returns Err with a clear message if neither exists. Used by
/// `git_branch delete` to enforce the documented merged-into-base contract.
async fn resolve_base_ref(dir: &str, base: &str) -> Result<String, String> {
    if run_git(git_command().args(["-C", dir, "rev-parse", "--verify", "--quiet", base]), "git")
        .await
        .is_ok_and(|run| run.status.success())
    {
        return Ok(base.to_string());
    }
    let remote = format!("origin/{}", base);
    if run_git(git_command().args(["-C", dir, "rev-parse", "--verify", "--quiet", &remote]), "git")
        .await
        .is_ok_and(|run| run.status.success())
    {
        return Ok(remote);
    }
    Err(format!(
        "Cannot verify merge status: neither '{}' nor 'origin/{}' exists locally. Fetch first.",
        base, base
    ))
}

/// `field` of the stored configuration; none on a machine that was never
/// set up. A read that failed is an error, in words for the tool's answer:
/// a token was called "not set" for one.
async fn stored_field(db: &WardsonDbClient, field: &str) -> Result<Option<serde_json::Value>, String> {
    match db.read("config.system", "config").await {
        Ok(mut doc) => Ok(doc.get_mut(field).map(serde_json::Value::take)),
        Err(e) if crate::db::error::is_not_found(&e) => Ok(None),
        Err(e) => Err(format!("Whether a git token is stored could not be read: {e}")),
    }
}

/// The GitHub token: the stored one (`/github-token`), else the brain's own
/// GITHUB_TOKEN, a development host's. In the OS that variable is the copy on
/// STATE, which is the token before this one where it could not be written.
pub async fn resolve_github_token(db: &WardsonDbClient) -> Result<Option<String>, String> {
    let stored = stored_field(db, "github_token").await?;
    let stored = stored.and_then(|v| v.as_str().filter(|t| !t.is_empty()).map(str::to_string));
    Ok(stored.or_else(|| std::env::var("GITHUB_TOKEN").ok().filter(|t| !t.is_empty())))
}

/// The configuration pair that injects GITHUB_TOKEN for HTTPS GitHub
/// remotes: `url.https://x-access-token:TOKEN@github.com/.insteadOf` =
/// `https://github.com/`. Empty without a token.
fn github_token_config(token: &Option<String>) -> Vec<(String, String)> {
    match token {
        Some(t) => vec![(
            format!("url.https://x-access-token:{}@github.com/.insteadOf", t),
            "https://github.com/".to_string(),
        )],
        None => vec![],
    }
}

/// Resolve per-host git tokens from WardSONDB `config.system.git_tokens`
/// (set via `/git-token <host> <token>`). Empty map when unconfigured.
pub async fn resolve_git_tokens(
    db: &WardsonDbClient,
) -> Result<std::collections::BTreeMap<String, String>, String> {
    let stored = stored_field(db, "git_tokens").await?;
    let tokens = stored.as_ref().and_then(|v| v.as_object()).into_iter().flatten();
    Ok(tokens.filter_map(|(host, v)| v.as_str().filter(|t| !t.is_empty()).map(|t| (host.clone(), t.to_string()))).collect())
}

/// Normalize an operator-supplied git host for `git_tokens` storage:
/// strip an `https://` scheme, any path, and trailing slashes; lowercase.
/// Rejects empty results, embedded whitespace, and credential/port junk
/// that would corrupt the insteadOf rewrite.
pub fn normalize_git_host(input: &str) -> Result<String, String> {
    let s = input.trim().to_lowercase();
    let s = s.strip_prefix("https://").or_else(|| s.strip_prefix("http://")).unwrap_or(&s);
    let s = s.split('/').next().unwrap_or("");
    if s.is_empty() {
        return Err("host is empty after normalization".to_string());
    }
    if s.chars().any(|c| c.is_whitespace()) || s.contains('@') {
        return Err(format!("'{}' is not a valid host", s));
    }
    Ok(s.to_string())
}

/// The insteadOf rewrite per configured host, as configuration pairs.
/// GitLab's PAT username over HTTPS is `oauth2` (also accepted by Gitea).
fn host_token_config(tokens: &std::collections::BTreeMap<String, String>) -> Vec<(String, String)> {
    tokens
        .iter()
        .map(|(host, token)| {
            (
                format!("url.https://oauth2:{}@{}/.insteadOf", token, host),
                format!("https://{}/", host),
            )
        })
        .collect()
}

/// The git auth configuration for a network operation (clone, push,
/// pull): the github.com rewrite plus one per configured host, for
/// [`git_command_with`]. BTreeMap iteration keeps host order
/// deterministic. Without the stored tokens the host would refuse the
/// operation, and the refusal would name the wrong cause: it is not run.
pub async fn git_auth_config(db: &WardsonDbClient) -> Result<Vec<(String, String)>, String> {
    let token = resolve_github_token(db).await?;
    let mut pairs = github_token_config(&token);
    pairs.extend(host_token_config(&resolve_git_tokens(db).await?));
    Ok(pairs)
}

/// The report of a clone that failed: git's stderr as it came, and after an
/// authentication failure one sentence more. GitHub, and GitLab, answer a
/// repository that does not exist or is private with the same challenge as
/// a rejected credential, so the message alone sends a reader to the token
/// when the URL is the fault (Embra #28: a typo'd URL read as a dead
/// token). The token rides the configuration environment (`git_auth_config`)
/// on every clone of its host, so whether one was offered is known here.
fn clone_failure_text(url: &str, stderr: &str, token_offered: bool) -> String {
    let auth_failed = stderr.contains("Authentication failed") || stderr.contains("could not read Username");
    if !auth_failed {
        return format!("git clone failed: {stderr}");
    }
    let token = if token_offered {
        "a stored token was offered and refused"
    } else {
        "no stored token was offered"
    };
    format!(
        "git clone failed: {stderr}\n\
         A host answers a missing or private repository with the same challenge as a rejected credential: \
         check that '{url}' exists and is readable first, then the token ({token}; /github-token or \
         /git-token stores one)."
    )
}

/// Clone a git repository into /embra/workspace/.
/// `subpath` may be a bare dirname (`myrepo`), a relative path under the
/// workspace (`repos/myrepo`), or an absolute path that lives under
/// `/embra/workspace/` (`/embra/workspace/repos/myrepo`). `..` segments are
/// rejected. A trailing `/` on the subpath appends the URL-derived repo name.
pub async fn git_clone(db: &WardsonDbClient, url: &str, subpath: Option<&str>) -> String {
    if let Err(e) = validate_clone_url(url) {
        return e;
    }

    let derived_name = url
        .rsplit('/')
        .next()
        .unwrap_or("repo")
        .trim_end_matches(".git")
        .to_string();

    let subpath_input = match subpath {
        Some(raw) if raw.ends_with('/') => format!("{}{}", raw, derived_name),
        Some(raw) => raw.to_string(),
        None => derived_name,
    };

    // The lexical jail, then the canonical check of what exists: a
    // destination under a symlinked directory that leaves the workspace is
    // refused before anything is created.
    let dest = match jailed_write_path(WORKSPACE_ROOT, &subpath_input).await {
        Ok(p) => p.display().to_string(),
        Err(e) => return e,
    };

    if std::path::Path::new(&dest).symlink_metadata().is_ok() {
        return format!("Directory already exists: {}", dest);
    }

    // The tokens ride the configuration environment (no token in URLs,
    // config files or argv).
    let auth = match git_auth_config(db).await {
        Ok(auth) => auth,
        Err(why) => return format!("git clone was not run. {why}"),
    };

    // Ensure the destination's parent directory exists so nested subpaths
    // like `repos/foo/bar` work on first use. git itself goes by the path
    // from here on.
    if let Some(parent) = std::path::Path::new(&dest).parent()
        && let Err(e) = jail::held_dir(parent)
    {
        return format!("git clone failed: {e}");
    }

    match run_git_within(
        GIT_NETWORK_TIMEOUT,
        git_command_with(&auth).args(["clone", "--", url, &dest]),
        "git clone",
        "git clone",
    )
    .await
    {
        Ok(run) => {
            if !run.status.success() {
                return clone_failure_text(url, run.failure(), !auth.is_empty());
            }
            format!("Cloned {} into {}", url, dest)
        }
        Err(e) => e,
    }
}

/// Run `git status` on a path.
pub async fn git_status(path: &str) -> String {
    let status = git_status_in(WORKSPACE_ROOT, path).await;
    format!("{status}\n{}", identity_said(&identity().await))
}

/// The identity commits are made as, as `git_status` ends with it: the one
/// the operator set with /git-setup, which git takes and no other
/// (`user.useConfigOnly`). No tool could say it before: the file is on STATE,
/// which no tool reads (the swarm tracker's #43), and a commit refused for
/// want of one named /git-setup only once it was tried.
fn identity_said(identity: &Result<(String, String), String>) -> String {
    match identity {
        Ok((name, email)) if !name.is_empty() && !email.is_empty() => format!("Commits are made as {name} <{email}>, the identity the operator set with /git-setup."),
        Ok(_) => "No identity is set for commits: a commit is refused until the operator sets one with /git-setup.".to_string(),
        Err(why) => format!("The identity commits are made as could not be read: {why}."),
    }
}

/// [`git_status`] against any root, for a test under a temporary directory:
/// the branch, its upstream and how far apart they are, then the changes.
async fn git_status_in(root: &str, path: &str) -> String {
    let dir = match git_dir_in(root, path).await {
        Ok(d) => d,
        Err(e) => return e,
    };
    match run_git(git_command().args(["-C", &dir, "status", "--short", "--branch"]), "git").await {
        Ok(run) => {
            if !run.status.success() {
                return format!("git status failed: {}", run.failure());
            }
            let mut lines = run.stdout.lines();
            let branch = lines.next().and_then(|line| line.strip_prefix("## ")).map(branch_said).unwrap_or_default();
            let changes: Vec<&str> = lines.filter(|line| !line.trim().is_empty()).collect();
            if changes.is_empty() {
                format!("Working tree clean at {dir}. {branch}").trim_end().to_string()
            } else {
                format!("=== git status ({dir}) ===\n{branch}\n{}", changes.join("\n"))
            }
        }
        Err(e) => e,
    }
}

/// What the first line of `git status --short --branch` says after `## `,
/// in words: the branch, its upstream and how far apart they are, as of the
/// last fetch.
fn branch_said(head: &str) -> String {
    if let Some(branch) = head.strip_prefix("No commits yet on ").or_else(|| head.strip_prefix("Initial commit on ")) {
        return format!("On branch {branch}, with no commits yet.");
    }
    if head.starts_with("HEAD (no branch)") {
        return "HEAD is detached: on no branch.".to_string();
    }
    let (refs, state) = head.split_once(" [").map_or((head, ""), |(refs, state)| (refs, state.trim_end_matches(']')));
    let Some((branch, upstream)) = refs.split_once("...") else {
        return format!("On branch {refs}, with no upstream.");
    };
    if state == "gone" {
        return format!("On branch {branch}, whose upstream {upstream} is gone.");
    }
    let count = |word: &str| state.split(", ").find_map(|part| part.strip_prefix(word)).and_then(|n| n.trim().parse::<u64>().ok()).unwrap_or(0);
    let commits = |n: u64| if n == 1 { "1 commit".to_string() } else { format!("{n} commits") };
    let apart = match (count("ahead "), count("behind ")) {
        (0, 0) => format!("even with {upstream}"),
        (ahead, 0) => format!("{} ahead of {upstream}", commits(ahead)),
        (0, behind) => format!("{} behind {upstream}", commits(behind)),
        (ahead, behind) => format!("{} ahead of {upstream} and {behind} behind it", commits(ahead)),
    };
    format!("On branch {branch}, {apart} (as of the last fetch).")
}

/// Run `git log` in a workspace repository, as [`git_log_argv`] reads the
/// call. When more commits match than the count shows, a last line says so
/// and how to page on.
pub async fn git_log(q: &GitLogArgs) -> String {
    git_log_in(WORKSPACE_ROOT, q).await
}

/// [`git_log`] against any root, for a test under a temporary directory.
async fn git_log_in(root: &str, q: &GitLogArgs) -> String {
    let (shown, listing) = match (git_log_argv(q, false), git_log_argv(q, true)) {
        (Ok(shown), Ok(listing)) => (shown, listing),
        (Err(e), _) | (_, Err(e)) => return e,
    };
    let dir = match git_dir_in(root, &q.path).await {
        Ok(d) => d,
        Err(e) => return e,
    };
    let run = match run_git(git_command().args(["-C", &dir, "log"]).args(&shown), "git").await {
        Ok(run) => run,
        Err(e) => return e,
    };
    if !run.status.success() {
        return format!("git log failed: {}", run.failure());
    }
    let mut out = format!("=== git log ({}) ===\n{}", dir, run.stdout);
    // Whether the count cut the list: the same commits, one more than it.
    let count = q.count.unwrap_or(GIT_LOG_COUNT);
    let cut = match run_git(git_command().args(["-C", &dir, "rev-list"]).args(&listing), "git").await {
        Ok(listed) if listed.status.success() => (listed.stdout.lines().count() > count as usize)
            .then(|| format!("[cut here: {} shown and more match; skip {} shows the next]", if count == 1 { "1 commit is".to_string() } else { format!("{count} commits are") }, q.skip.unwrap_or(0).saturating_add(count))),
        Ok(listed) => Some(format!("[whether more commits match was not told: {}]", listed.failure())),
        Err(e) => Some(format!("[whether more commits match was not told: {e}]")),
    };
    if let Some(cut) = cut {
        if !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str(&cut);
    }
    out
}

/// Run `git add` on `files`, each one path as git takes it. Write
/// operation — workspace restricted.
pub async fn git_add(path: &str, files: &[String]) -> String {
    git_add_in(WORKSPACE_ROOT, path, files).await
}

/// [`git_add`] against any root, for a test under a temporary directory.
async fn git_add_in(root: &str, path: &str, files: &[String]) -> String {
    if files.is_empty() {
        return "Denied: git_add's files names at least one path (\".\" stages everything).".to_string();
    }
    for f in files {
        if let Err(e) = positional(f, "file") {
            return e;
        }
    }
    let dir = match git_dir_in(root, path).await {
        Ok(d) => d,
        Err(e) => return e,
    };
    match run_git(git_command().args(["-C", &dir, "add", "--"]).args(files), "git").await {
        Ok(run) => {
            if !run.status.success() {
                return format!("git add failed: {}", run.failure());
            }
            format!("Staged files in {}: {}", dir, files.join(", "))
        }
        Err(e) => e,
    }
}

/// Run `git commit -m <message>` in a workspace repository. The message is
/// passed to git exactly as given: JSON carries real newlines, so a blank
/// line after the first line separates the subject from the body.
pub async fn git_commit(path: &str, message: &str) -> String {
    git_commit_in(WORKSPACE_ROOT, path, message).await
}

/// [`git_commit`] against any root, for a test under a temporary directory.
async fn git_commit_in(root: &str, path: &str, message: &str) -> String {
    let dir = match git_dir_in(root, path.trim()).await {
        Ok(d) => d,
        Err(e) => return e,
    };
    let message = message.trim();

    match run_git(git_command().args(["-C", &dir, "commit", "-m", message]), "git").await {
        Ok(run) => {
            if !run.status.success() {
                return without_identity("git commit", run.failure()).unwrap_or_else(|| format!("git commit failed: {}", run.failure()));
            }
            format!("Committed in {}:\n{}", dir, run.stdout.trim())
        }
        Err(e) => e,
    }
}

/// Run `git push`. Write operation — workspace restricted.
pub async fn git_push(db: &WardsonDbClient, path: &str) -> String {
    let dir = match git_dir(path.trim()).await {
        Ok(d) => d,
        Err(e) => return e,
    };

    let auth = match git_auth_config(db).await {
        Ok(auth) => auth,
        Err(why) => return format!("git push was not run. {why}"),
    };

    match run_git_within(GIT_NETWORK_TIMEOUT, git_command_with(&auth).args(["-C", &dir, "push"]), "git", "git push").await {
        Ok(run) => {
            if !run.status.success() {
                return format!("git push failed: {}", run.failure());
            }
            format!("Pushed from {}:\n{}", dir, run.report())
        }
        Err(e) => e,
    }
}

/// Run `git pull`. Write operation — workspace restricted.
pub async fn git_pull(db: &WardsonDbClient, path: &str) -> String {
    let dir = match git_dir(path.trim()).await {
        Ok(d) => d,
        Err(e) => return e,
    };

    let auth = match git_auth_config(db).await {
        Ok(auth) => auth,
        Err(why) => return format!("git pull was not run. {why}"),
    };

    match run_git_within(GIT_NETWORK_TIMEOUT, git_command_with(&auth).args(["-C", &dir, "pull"]), "git", "git pull").await {
        Ok(run) => {
            if !run.status.success() {
                return without_identity("git pull", run.failure()).unwrap_or_else(|| format!("git pull failed: {}", run.failure()));
            }
            format!("Pulled in {}:\n{}", dir, run.stdout.trim())
        }
        Err(e) => e,
    }
}

/// The argv of `git fetch` after `-C <dir>`: the flags, then `--`, then the
/// remote and the optional branch. The remote is a name or a URL
/// (`fetch_remote`: a URL through the clone tool's validator), the branch
/// is refused when it begins with `-` (`positional`). A fetch moves the
/// remote-tracking refs (and tags) only; the working tree and the current
/// branch are untouched, which is what makes it safe before a merge, a push
/// or a status, and from a cron.
fn git_fetch_args<'a>(remote: &'a str, branch: Option<&'a str>, prune: bool, tags: bool) -> Result<Vec<&'a str>, String> {
    let mut args = vec!["fetch"];
    if prune {
        args.push("--prune");
    }
    if tags {
        args.push("--tags");
    }
    args.push("--");
    args.push(fetch_remote(remote)?);
    if let Some(b) = branch {
        args.push(positional(b, "branch")?);
    }
    Ok(args)
}

/// Run `git fetch` in a workspace repository. git reports the ref updates
/// on stderr, so the report carries both streams; nothing to report means
/// the remote-tracking refs were already current.
pub async fn git_fetch(db: &WardsonDbClient, path: &str, remote: &str, branch: Option<&str>, prune: bool, tags: bool) -> String {
    let fetch = match git_fetch_args(remote, branch, prune, tags) {
        Ok(a) => a,
        Err(e) => return e,
    };
    let dir = match git_dir(path.trim()).await {
        Ok(d) => d,
        Err(e) => return e,
    };

    let auth = match git_auth_config(db).await {
        Ok(auth) => auth,
        Err(why) => return format!("git fetch was not run. {why}"),
    };
    let url = remote_is_url(remote);
    let before = if url { None } else { fetched_refs(&dir, remote).await };

    match run_git_within(GIT_NETWORK_TIMEOUT, git_command_with(&auth).args(["-C", &dir]).args(&fetch), "git", "git fetch").await {
        Ok(run) => {
            if !run.status.success() {
                return format!("git fetch failed: {}", run.failure());
            }
            let report = format!("{}\n{}", run.stderr.trim(), run.stdout.trim()).trim().to_string();
            let after = if url { None } else { fetched_refs(&dir, remote).await };
            fetch_said(remote, &dir, url, before, after, &report)
        }
        Err(e) => e,
    }
}

/// A fetch's remote is a URL (`://`, or the scp form's `:` before any
/// `/`), as `fetch_remote` reads it, and no name of a remote.
fn remote_is_url(remote: &str) -> bool {
    remote.contains("://") || remote.find(':').is_some_and(|c| c > 0 && !remote[..c].contains('/'))
}

/// The refs a fetch of `remote` may move, each with the commit it names:
/// its remote-tracking branches and the tags. None when git did not list
/// them.
async fn fetched_refs(dir: &str, remote: &str) -> Option<Vec<(String, String)>> {
    let tracking = format!("refs/remotes/{remote}/");
    let run = run_git(git_command().args(["-C", dir, "for-each-ref", "--format=%(refname) %(objectname)", &tracking, "refs/tags/"]), "git").await.ok()?;
    run.status.success().then(|| run.stdout.lines().filter_map(|line| line.split_once(' ')).map(|(name, at)| (name.to_string(), at.to_string())).collect())
}

/// What a fetch says. From a URL, that no remote-tracking ref holds what it
/// fetched: it is in FETCH_HEAD alone. From a remote, whether anything
/// moved, judged by its refs before and after, since git writes a line for
/// a branch it is named even when nothing moved; refs git did not list are
/// judged by whether git said anything. git's own lines follow.
fn fetch_said(remote: &str, dir: &str, url: bool, before: Option<Vec<(String, String)>>, after: Option<Vec<(String, String)>>, report: &str) -> String {
    let lines = if report.is_empty() { String::new() } else { format!("\n{report}") };
    if url {
        return format!("Fetched {remote} in {dir}: a URL has no remote-tracking ref, so what was fetched is in FETCH_HEAD alone.{lines}");
    }
    let unmoved = match (before, after) {
        (Some(before), Some(after)) => before == after,
        _ => report.is_empty(),
    };
    if unmoved {
        format!("Fetched {remote} in {dir}: nothing new, its remote-tracking refs and the tags are as they were.{lines}")
    } else {
        format!("Fetched {remote} in {dir}:{lines}")
    }
}

/// When git refused to make a commit for want of an identity (it takes it
/// from the configuration alone: `user.useConfigOnly`), what the operator
/// does about it, with git's own words after.
fn without_identity(what: &str, failure: &str) -> Option<String> {
    let missing = ["Please tell me who you are", "auto-detection is disabled", "empty ident name"].iter().any(|said| failure.contains(said));
    missing.then(|| format!("{what} failed: no name and email are set for git here; the operator sets them with /git-setup. git said: {}", failure.trim()))
}

/// Run `git diff`, of one file when `file` is given. Workspace restricted.
pub async fn git_diff(path: &str, file: Option<&str>) -> String {
    let dir = match git_dir(path).await {
        Ok(d) => d,
        Err(e) => return e,
    };

    let mut args = vec!["-C", &dir, "diff"];
    if let Some(f) = file {
        args.push("--");
        args.push(f);
    }

    match run_git(git_command().args(&args), "git").await {
        Ok(run) => {
            if !run.status.success() {
                return format!("git diff failed: {}", run.failure());
            }
            if run.stdout.trim().is_empty() {
                format!("No changes in {}", dir)
            } else {
                format!("=== git diff ({}) ===\n{}", dir, run.stdout)
            }
        }
        Err(e) => e,
    }
}

/// Run `git branch`: list (`GitBranchAction::List`), create a branch
/// (`Create`, workspace restricted), or delete one (`Delete`): the safe
/// delete requires the branch merged into `base` (`main` by default), the
/// forced one (`force`) discards unmerged commits.
///
/// The safe delete enforces an explicit merge-base check before invoking
/// `git branch -d`. Git's own `-d` is permissive — any tracking ref (including
/// `origin/<branch>`) makes a branch deletable, so a pushed-but-unmerged branch
/// would slip through. We pre-check `git merge-base --is-ancestor` against the
/// base ref (default `main`, falling back to `origin/<base>` if no local copy).
/// Closes Embra_Debug #49.
///
/// The forced delete is the escape hatch for throwaway/spike branches
/// that the caller explicitly wants to discard unmerged — runs `git branch -D`
/// and skips both the base lookup and the merge-base check. Closes
/// Embra_Debug #55.
pub async fn git_branch(
    path: &str,
    action: GitBranchAction,
    name: Option<&str>,
    base: Option<&str>,
    force: bool,
) -> String {
    // Every positional is refused before the directory is resolved, so a
    // bad argument never reaches the filesystem.
    let name = match (&action, name) {
        (GitBranchAction::List, _) => None,
        (GitBranchAction::Create | GitBranchAction::Delete, None) => {
            return format!("git_branch action={:?} requires a name.", action);
        }
        (GitBranchAction::Create | GitBranchAction::Delete, Some(n)) => match positional(n, "branch") {
            Ok(n) => Some(n),
            Err(e) => return e,
        },
    };
    let base = match (&action, base) {
        (GitBranchAction::Delete, base) => match positional(base.unwrap_or("main"), "base") {
            Ok(b) => Some(b),
            Err(e) => return e,
        },
        _ => None,
    };
    if matches!(action, GitBranchAction::List) && path.trim().is_empty() {
        return git_branch_list(WORKSPACE_ROOT).await;
    }
    let dir = match git_dir(path).await {
        Ok(d) => d,
        Err(e) => return e,
    };

    let Some(name) = name else {
        // List form.
        return git_branch_list(&dir).await;
    };

    if matches!(action, GitBranchAction::Create) {
        return match run_git(git_command().args(["-C", &dir, "branch", name]), "git").await {
            Ok(run) => {
                if !run.status.success() {
                    return format!("git branch failed: {}", run.failure());
                }
                format!("Created branch '{}' in {}", name, dir)
            }
            Err(e) => e,
        };
    }

    if force {
        return match run_git(git_command().args(["-C", &dir, "branch", "-D", name]), "git").await {
            Ok(run) => {
                if !run.status.success() {
                    return format!("git branch failed: {}", run.failure());
                }
                format!("Force-deleted branch '{}' in {} (unmerged commits discarded)", name, dir)
            }
            Err(e) => e,
        };
    }

    let base = base.unwrap_or("main");

    // Resolve a usable base ref: prefer local, fall back to origin/<base>.
    let base_ref = match resolve_base_ref(&dir, base).await {
        Ok(r) => r,
        Err(e) => return e,
    };

    // merge-base --is-ancestor exits 0 if branch tip is reachable from base,
    // 1 if not. Anything else is an unexpected git error.
    let ancestor = run_git(
        git_command().args([
            "-C",
            &dir,
            "merge-base",
            "--is-ancestor",
            &format!("refs/heads/{}", name),
            &base_ref,
        ]),
        "git merge-base",
    )
    .await;
    match ancestor {
        Ok(run) => match run.status.code() {
            Some(0) => {} // merged — fall through to delete
            Some(1) => {
                return format!(
                    "Refusing delete: branch '{}' has commits not reachable from '{}'. \
                     Merge it first, pass a different base if you're targeting a non-default \
                     integration branch, or use force=true to discard unmerged commits.",
                    name, base_ref
                );
            }
            _ => {
                return format!(
                    "Cannot verify merge status of '{}' against '{}': {}",
                    name, base_ref, run.failure()
                );
            }
        },
        Err(e) => return e,
    }

    // Our `merge-base --is-ancestor` check above is the authoritative
    // merge validation against the caller-supplied base — exit 0 means
    // every commit reachable from the branch is reachable from base_ref,
    // which is the git definition of "merged into base_ref". git's own
    // `-d` check is narrower (HEAD or the branch's upstream only) and
    // cannot consult an arbitrary third ref, so it refuses valid-per-our-
    // contract deletions when base_ref is neither HEAD nor upstream.
    // Use `-D` here to finalize what our pre-check already authorized —
    // this is not a force-delete semantically (the merged-into-base
    // guarantee still holds), it just bypasses a redundant narrower
    // check. Closes Embra_Debug #56.
    match run_git(git_command().args(["-C", &dir, "branch", "-D", name]), "git").await {
        Ok(run) => {
            if !run.status.success() {
                return format!("git branch failed: {}", run.failure());
            }
            format!("Deleted branch '{}' in {} (verified merged into '{}')", name, dir, base_ref)
        }
        Err(e) => e,
    }
}

async fn git_branch_list(dir: &str) -> String {
    match run_git(git_command().args(["-C", dir, "branch", "-a"]), "git").await {
        Ok(run) => {
            if !run.status.success() {
                return format!("git branch failed: {}", run.failure());
            }
            format!("=== Branches ({}) ===\n{}", dir, run.stdout)
        }
        Err(e) => e,
    }
}

/// Run `git checkout`. Write operation — workspace restricted. The `--`
/// behind the name says that it is no path: of a name that is a file's or a
/// directory's (`README.md`, `.`) git would restore those files, and what
/// was changed in them and not staged would be gone.
pub async fn git_checkout(path: &str, branch: &str) -> String {
    git_checkout_in(WORKSPACE_ROOT, path, branch).await
}

/// [`git_checkout`] against any root, for a test under a temporary directory.
async fn git_checkout_in(root: &str, path: &str, branch: &str) -> String {
    let branch = match positional(branch, "branch") {
        Ok(b) => b,
        Err(e) => return e,
    };
    let dir = match git_dir_in(root, path).await {
        Ok(d) => d,
        Err(e) => return e,
    };

    match run_git(git_command().args(["-C", &dir, "checkout", branch, "--"]), "git").await {
        Ok(run) => {
            if !run.status.success() {
                return format!("git checkout failed: {}", run.failure());
            }
            format!("Checked out '{}' in {}:\n{}", branch, dir, run.report())
        }
        Err(e) => e,
    }
}

/// Merge a branch into the current branch of a workspace repository, with
/// a merge commit even where a fast-forward would do when `no_ff`.
///
/// On conflict, returns git's stdout and stderr so the caller can inspect
/// the conflicted paths and resolve them via the `file_*` tools, then
/// stage the resolutions with `git_add` and finalize with `git_commit`.
/// No automatic abort — the caller owns the resolution path. Closes
/// Embra_Debug #55.
pub async fn git_merge(path: &str, branch: &str, no_ff: bool) -> String {
    git_merge_in(WORKSPACE_ROOT, path, branch, no_ff).await
}

/// [`git_merge`] against any root, for a test under a temporary directory.
async fn git_merge_in(root: &str, path: &str, branch: &str, no_ff: bool) -> String {
    let branch = match positional(branch, "branch") {
        Ok(b) => b,
        Err(e) => return e,
    };
    let dir = match git_dir_in(root, path).await {
        Ok(d) => d,
        Err(e) => return e,
    };

    let mut args: Vec<String> = vec!["-C".to_string(), dir.clone(), "merge".to_string()];
    if no_ff {
        args.push("--no-ff".to_string());
    }
    args.push(branch.to_string());

    match run_git(git_command().args(&args), "git merge").await {
        Ok(run) => {
            if run.status.success() {
                let ff_tag = if no_ff { " (no-ff)" } else { "" };
                format!(
                    "Merged '{}' into current branch of {}{}:\n{}",
                    branch, dir, ff_tag, run.report()
                )
            } else if let Some(said) = without_identity("git merge", &run.stderr) {
                said
            } else {
                format!(
                    "git merge failed in {} (likely conflicts — resolve via file_* tools, then git_add + git_commit, or run `git merge --abort` manually):\n--- stdout ---\n{}\n--- stderr ---\n{}",
                    dir, run.stdout, run.stderr
                )
            }
        }
        Err(e) => e,
    }
}

/// Stage a file removal with git rm, each of `files` one path as git
/// takes it. Workspace restricted.
pub async fn git_rm(path: &str, files: &[String]) -> String {
    git_rm_in(WORKSPACE_ROOT, path, files).await
}

/// [`git_rm`] against any root, for a test under a temporary directory.
async fn git_rm_in(root: &str, path: &str, files: &[String]) -> String {
    if files.is_empty() {
        return "Denied: git_rm's files names at least one path.".to_string();
    }
    for f in files {
        if let Err(e) = positional(f, "file") {
            return e;
        }
    }
    let dir = match git_dir_in(root, path).await {
        Ok(d) => d,
        Err(e) => return e,
    };

    match run_git(git_command().args(["-C", &dir, "rm", "--"]).args(files), "git rm").await {
        Ok(run) => {
            if run.status.success() {
                format!(
                    "Removed and staged in {}:\n{}",
                    dir,
                    if run.stdout.is_empty() { &run.stderr } else { &run.stdout }
                )
            } else {
                format!("git rm failed in {}:\n{}", dir, run.stderr)
            }
        }
        Err(e) => e,
    }
}

/// Move or rename a tracked file with git mv. Workspace restricted.
/// Handles case-sensitive renames on case-insensitive filesystems (e.g. File.rs → file.rs)
/// that plain `file_move` + `git_add` cannot.
pub async fn git_mv(path: &str, source: &str, destination: &str) -> String {
    git_mv_in(WORKSPACE_ROOT, path, source, destination).await
}

/// [`git_mv`] against any root, for a test under a temporary directory.
async fn git_mv_in(root: &str, path: &str, source: &str, destination: &str) -> String {
    let (src, dst) = match (positional(source, "source"), positional(destination, "destination")) {
        (Ok(s), Ok(d)) => (s, d),
        (Err(e), _) | (_, Err(e)) => return e,
    };
    // git checks no name it moves a file to: `.git/commondir` is one, and the
    // next git reads its configuration from where that file says. Both ends
    // go through the file tools' two steps, against the directory git runs in.
    let at = match real_dir_in(root, path).await {
        Ok(at) => at,
        Err(e) => return e,
    };
    let under = at.root.display().to_string();
    let end = |name: &str| at.path.join(name).display().to_string();
    if let Err(e) = jail::jailed_remove_path(&under, &end(src)).await {
        return e;
    }
    if let Err(e) = jail::jailed_write_path(&under, &end(dst)).await {
        return e;
    }
    let dir = at.path.display().to_string();

    match run_git(git_command().args(["-C", &dir, "mv", "--", src, dst]), "git mv").await {
        Ok(run) => {
            if run.status.success() {
                format!("git mv: {} → {} in {}", src, dst, dir)
            } else {
                format!("git mv failed in {}:\n{}{}", dir, run.stdout, run.stderr)
            }
        }
        Err(e) => e,
    }
}

// -- Git repository tools -----------------------------------------------

#[derive(Debug, Deserialize, JsonSchema)]
#[embra_tool(
    name = "git_clone",
    is_side_effectful = true,
    description = "Clone a git repository into /embra/workspace/. HTTPS uses the stored token of the host, GitHub's or one the operator stored with /git-token; SSH is also supported. url is https://, http://, ssh://, git:// or user@host:path; a local path or a file:// URL is refused. subpath may be a bare directory name (`myrepo`), a workspace-relative path (`repos/myrepo`), or an absolute path under the workspace (`/embra/workspace/repos/myrepo`); if omitted, the repo name is derived from the URL."
)]
pub struct GitCloneArgs {
    pub url: String,
    #[serde(default)]
    pub subpath: Option<String>,
}

impl GitCloneArgs {
    pub async fn run(self, ctx: DispatchContext<'_>) -> Result<String, DispatchError> {
        let subpath = self.subpath.as_deref().filter(|s| !s.is_empty());
        Ok(git_clone(ctx.db, &self.url, subpath).await)
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[embra_tool(
    name = "git_status",
    description = "Show `git status` for a directory under /embra/workspace. path may be absolute (`/embra/workspace/repo`) or relative (`repo`). The last line names the identity commits are made as, which the operator sets with /git-setup, or says that none is set."
)]
pub struct GitStatusArgs {
    pub path: String,
}

impl GitStatusArgs {
    pub async fn run(self, _ctx: DispatchContext<'_>) -> Result<String, DispatchError> {
        Ok(git_status(&self.path).await)
    }
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[embra_tool(
    name = "git_log",
    description = "Show the git log of a repository under /embra/workspace, newest first: one line a commit, the short id and the subject, unless `format` says otherwise. `count` is how many commits, default 20; when more match, a last line says so, and `skip` pages back. `revision` is what to list from: a branch, a tag, a commit or a range (`main..topic`). `paths` lists only the commits that touch them, a path no longer in the tree too. `grep`, `author`, `since` and `until` filter, each value passed whole, spaces kept. `format` is git's `--format`: a named format (`oneline`, `short`, `medium`, `full`, `fuller`) or a template (`%H %an %ad %s`: the full id, the author, the date, the subject). `flags` takes `oneline`, `graph`, `stat`, `decorate`, `no-merges`, `merges`, `reverse`, `all`, `first-parent`, `name-only`, `name-status` and `patch`; any other is refused. path may be absolute (`/embra/workspace/repo`) or relative (`repo`)."
)]
pub struct GitLogArgs {
    pub path: String,
    /// How many commits: default 20.
    #[serde(default)]
    pub count: Option<u32>,
    /// How many of the newest matching commits to pass over: to page back.
    #[serde(default)]
    pub skip: Option<u32>,
    /// What to list from: a branch, a tag, a commit or a range; default the checked-out branch.
    #[serde(default)]
    pub revision: Option<String>,
    /// Only the commits that touch these paths, each one item.
    #[serde(default)]
    pub paths: Option<Vec<String>>,
    /// Only the commits whose message matches this pattern.
    #[serde(default)]
    pub grep: Option<String>,
    /// Only the commits whose author matches this, a name or an email.
    #[serde(default)]
    pub author: Option<String>,
    /// Only the commits after this date (`2026-12-01`, `2 weeks ago`).
    #[serde(default)]
    pub since: Option<String>,
    /// Only the commits before this date.
    #[serde(default)]
    pub until: Option<String>,
    /// git's --format: a named format or a template; default one line a commit.
    #[serde(default)]
    pub format: Option<String>,
    /// How a commit is shown and which are listed, by name, as the description lists them.
    #[serde(default)]
    pub flags: Option<Vec<String>>,
}

impl GitLogArgs {
    pub async fn run(self, _ctx: DispatchContext<'_>) -> Result<String, DispatchError> {
        Ok(git_log(&self).await)
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[embra_tool(
    name = "git_add",
    is_side_effectful = true,
    description = "Stage files for commit in a workspace repository. path may be absolute (`/embra/workspace/repo`) or relative (`repo`)."
)]
pub struct GitAddArgs {
    pub path: String,
    /// The paths to stage, each one item (a path with a space is one item); [\".\"] stages everything.
    pub files: Vec<String>,
}

impl GitAddArgs {
    pub async fn run(self, _ctx: DispatchContext<'_>) -> Result<String, DispatchError> {
        Ok(git_add(&self.path, &self.files).await)
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[embra_tool(
    name = "git_commit",
    is_side_effectful = true,
    description = "Commit staged changes in a workspace repository. The message is passed to git as given but for the whitespace at its two ends: a blank line after the first line separates the subject from the body. path may be absolute (`/embra/workspace/repo`) or relative (`repo`)."
)]
pub struct GitCommitArgs {
    pub path: String,
    pub message: String,
}

impl GitCommitArgs {
    pub async fn run(self, _ctx: DispatchContext<'_>) -> Result<String, DispatchError> {
        Ok(git_commit(&self.path, &self.message).await)
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[embra_tool(
    name = "git_push",
    is_side_effectful = true,
    description = "Push local commits to the remote branch of a workspace repository. path may be absolute (`/embra/workspace/repo`) or relative (`repo`)."
)]
pub struct GitPushArgs {
    pub path: String,
}

impl GitPushArgs {
    pub async fn run(self, ctx: DispatchContext<'_>) -> Result<String, DispatchError> {
        Ok(git_push(ctx.db, &self.path).await)
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[embra_tool(
    name = "git_pull",
    is_side_effectful = true,
    description = "Pull from the remote branch into a workspace repository. path may be absolute (`/embra/workspace/repo`) or relative (`repo`)."
)]
pub struct GitPullArgs {
    pub path: String,
}

impl GitPullArgs {
    pub async fn run(self, ctx: DispatchContext<'_>) -> Result<String, DispatchError> {
        Ok(git_pull(ctx.db, &self.path).await)
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[embra_tool(
    name = "git_fetch",
    is_side_effectful = true,
    description = "Fetch from a remote into a workspace repository without merging: updates the remote-tracking branches (and tags with tags=true) and leaves the working tree and the current branch untouched. Use it before git_log with a revision like main..origin/main to review incoming work, before git_push to learn whether the remote moved, or with prune=true to drop remote-tracking branches the remote has deleted. remote defaults to origin; branch narrows the fetch to one branch. path may be absolute (`/embra/workspace/repo`) or relative (`repo`)."
)]
pub struct GitFetchArgs {
    pub path: String,
    /// Remote to fetch from. Defaults to `origin`.
    #[serde(default)]
    pub remote: Option<String>,
    /// One branch to fetch; every branch of the remote when omitted.
    #[serde(default)]
    pub branch: Option<String>,
    /// Remove remote-tracking branches the remote no longer has (`--prune`).
    #[serde(default)]
    pub prune: bool,
    /// Fetch tags as well (`--tags`).
    #[serde(default)]
    pub tags: bool,
}

impl GitFetchArgs {
    pub async fn run(self, ctx: DispatchContext<'_>) -> Result<String, DispatchError> {
        let remote = self.remote.as_deref().unwrap_or("origin");
        Ok(git_fetch(ctx.db, &self.path, remote, self.branch.as_deref(), self.prune, self.tags).await)
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[embra_tool(
    name = "git_diff",
    description = "Show unstaged changes in a workspace repository: the working tree against the index, so what git_add staged is not shown. Optional file narrows the diff to a single path. path may be absolute (`/embra/workspace/repo`) or relative (`repo`)."
)]
pub struct GitDiffArgs {
    pub path: String,
    #[serde(default)]
    pub file: Option<String>,
}

impl GitDiffArgs {
    pub async fn run(self, _ctx: DispatchContext<'_>) -> Result<String, DispatchError> {
        let file = self.file.as_deref().filter(|f| !f.is_empty());
        Ok(git_diff(&self.path, file).await)
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum GitBranchAction {
    /// List branches (default).
    List,
    /// Create a new branch named `name`.
    Create,
    /// Delete branch `name` (refuses unmerged branches).
    Delete,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[embra_tool(
    name = "git_branch",
    is_side_effectful = true,
    description = "List, create, or delete branches in a workspace repository. action=list returns current branches; action=create requires name; action=delete requires name and refuses any branch with commits not yet merged into the base ref (default `main`, override via `base`); the merge check falls back to `origin/<base>` if no local copy exists. Set force=true on action=delete to bypass the merge check and discard unmerged commits (maps to `git branch -D`) — use this for throwaway/spike branches. path may be absolute (`/embra/workspace/repo`) or relative (`repo`)."
)]
pub struct GitBranchArgs {
    pub path: String,
    #[serde(default = "default_git_branch_action")]
    pub action: GitBranchAction,
    #[serde(default)]
    pub name: Option<String>,
    /// Integration base for the merged-into check on action=delete.
    /// Defaults to `main`. Ignored for list/create and for force-delete.
    #[serde(default)]
    pub base: Option<String>,
    /// When true on action=delete, skip the merge-base check and run
    /// `git branch -D`. Ignored for list/create. Defaults to false.
    #[serde(default)]
    pub force: Option<bool>,
}

fn default_git_branch_action() -> GitBranchAction {
    GitBranchAction::List
}

impl GitBranchArgs {
    pub async fn run(self, _ctx: DispatchContext<'_>) -> Result<String, DispatchError> {
        Ok(git_branch(
            &self.path,
            self.action,
            self.name.as_deref(),
            self.base.as_deref(),
            self.force.unwrap_or(false),
        )
        .await)
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[embra_tool(
    name = "git_checkout",
    is_side_effectful = true,
    description = "Switch to a branch in a workspace repository. Uncommitted changes are carried over, and git refuses the switch where it would overwrite one. path may be absolute (`/embra/workspace/repo`) or relative (`repo`)."
)]
pub struct GitCheckoutArgs {
    pub path: String,
    pub branch: String,
}

impl GitCheckoutArgs {
    pub async fn run(self, _ctx: DispatchContext<'_>) -> Result<String, DispatchError> {
        Ok(git_checkout(&self.path, &self.branch).await)
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[embra_tool(
    name = "git_merge",
    is_side_effectful = true,
    description = "Merge `branch` into the current branch of a workspace repository. path may be absolute (`/embra/workspace/repo`) or relative (`repo`). Set no_ff=true to force a merge commit even when fast-forward is possible. On conflict, returns git's output so the caller can resolve via file_* tools and finalize with git_add + git_commit."
)]
pub struct GitMergeArgs {
    pub path: String,
    /// Source branch to merge into the current branch.
    pub branch: String,
    /// When true, creates a merge commit even if a fast-forward would work.
    /// Defaults to false.
    #[serde(default)]
    pub no_ff: Option<bool>,
}

impl GitMergeArgs {
    pub async fn run(self, _ctx: DispatchContext<'_>) -> Result<String, DispatchError> {
        Ok(git_merge(&self.path, &self.branch, self.no_ff.unwrap_or(false)).await)
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[embra_tool(
    name = "git_rm",
    is_side_effectful = true,
    description = "Stage file removal in a workspace repository (git rm). path may be absolute (`/embra/workspace/repo`) or relative (`repo`)."
)]
pub struct GitRmArgs {
    pub path: String,
    /// The paths to remove, each one item.
    pub files: Vec<String>,
}

impl GitRmArgs {
    pub async fn run(self, _ctx: DispatchContext<'_>) -> Result<String, DispatchError> {
        Ok(git_rm(&self.path, &self.files).await)
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[embra_tool(
    name = "git_mv",
    is_side_effectful = true,
    description = "git mv — tracked rename/move within a workspace repository. Preserves history and handles case-sensitive renames on case-insensitive filesystems. path may be absolute (`/embra/workspace/repo`) or relative (`repo`)."
)]
pub struct GitMvArgs {
    pub path: String,
    pub source: String,
    pub destination: String,
}

impl GitMvArgs {
    pub async fn run(self, _ctx: DispatchContext<'_>) -> Result<String, DispatchError> {
        Ok(git_mv(&self.path, &self.source, &self.destination).await)
    }
}

#[cfg(test)]
mod native_args_tests {
    use super::*;

    #[test]
    fn git_clone_subpath_optional() {
        let a: GitCloneArgs =
            serde_json::from_value(serde_json::json!({"url": "https://github.com/x/y"})).unwrap();
        assert_eq!(a.url, "https://github.com/x/y");
        assert_eq!(a.subpath, None);

        let b: GitCloneArgs = serde_json::from_value(serde_json::json!({
            "url": "https://github.com/x/y", "subpath": "repos/y"
        }))
        .unwrap();
        assert_eq!(b.subpath.as_deref(), Some("repos/y"));
    }

    #[test]
    fn git_branch_action_roundtrip() {
        let list: GitBranchArgs =
            serde_json::from_value(serde_json::json!({"path": "/embra/workspace/x"})).unwrap();
        assert!(matches!(list.action, GitBranchAction::List));
        assert!(list.base.is_none());

        let create: GitBranchArgs = serde_json::from_value(serde_json::json!({
            "path": "/w/x", "action": "create", "name": "feature-foo"
        }))
        .unwrap();
        assert!(matches!(create.action, GitBranchAction::Create));
        assert_eq!(create.name.as_deref(), Some("feature-foo"));
        assert!(create.base.is_none());

        // Embra_Debug #49: delete accepts an optional `base` for the
        // merged-into check; default is treated as `main` at dispatch time.
        let delete_default: GitBranchArgs = serde_json::from_value(serde_json::json!({
            "path": "/w/x", "action": "delete", "name": "feature-foo"
        }))
        .unwrap();
        assert!(matches!(delete_default.action, GitBranchAction::Delete));
        assert!(delete_default.base.is_none());

        let delete_explicit: GitBranchArgs = serde_json::from_value(serde_json::json!({
            "path": "/w/x", "action": "delete", "name": "feature-foo", "base": "develop"
        }))
        .unwrap();
        assert_eq!(delete_explicit.base.as_deref(), Some("develop"));

        // Embra_Debug #55: force is optional, defaults to None/false.
        assert!(delete_explicit.force.is_none());

        let delete_force: GitBranchArgs = serde_json::from_value(serde_json::json!({
            "path": "/w/x", "action": "delete", "name": "spike", "force": true
        }))
        .unwrap();
        assert_eq!(delete_force.force, Some(true));
    }

    /// A git tool runs in a directory under the workspace by its real path:
    /// a workspace link to a repository outside it is refused before git
    /// runs, as every writer refuses it (the verification of 2026-10-24).
    #[tokio::test]
    async fn a_git_tool_refuses_a_workspace_link_to_an_outside_repository() {
        let base = std::env::temp_dir().join(format!("embra-git-dir-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let root = base.join("workspace");
        let outside = base.join("outside");
        std::fs::create_dir_all(root.join("repo")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, root.join("link")).unwrap();
        let root_s = root.to_str().unwrap();
        let inside = git_dir_in(root_s, "repo").await.unwrap();
        assert!(inside.ends_with("/workspace/repo"), "{inside}");
        let err = git_dir_in(root_s, "link").await.unwrap_err();
        assert!(err.contains("outside"), "{err}");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// A git that talks to a remote runs under `GIT_NETWORK_TIMEOUT`: past
    /// it the child is killed with the future and the tool says so, instead
    /// of holding the dispatcher for the ten-minute backstop.
    #[tokio::test]
    async fn a_git_past_its_network_budget_is_ended_and_named() {
        let err = run_git_within(
            std::time::Duration::from_millis(50),
            crate::tools::subprocess("sleep").arg("5"),
            "git",
            "git probe",
        )
        .await
        .unwrap_err();
        assert_eq!(err, "git probe timed out after 0 seconds");
        assert_eq!(GIT_NETWORK_TIMEOUT.as_secs(), 120);
    }

    /// The typed arguments become the string form `git_branch` parses:
    /// force=true the `delete-force` keyword, force unset plain `delete` with
    /// its base. A field with whitespace is refused before the string is
    /// built: the parser splits on it, so `name = "delete x"` under
    /// action=create read as a delete of `x` (the verification of 2026-10-24).
    #[test]
    fn git_merge_args_no_ff_optional() {
        let a: GitMergeArgs = serde_json::from_value(serde_json::json!({
            "path": "/embra/workspace/x", "branch": "feature-foo"
        }))
        .unwrap();
        assert_eq!(a.path, "/embra/workspace/x");
        assert_eq!(a.branch, "feature-foo");
        assert!(a.no_ff.is_none());

        let b: GitMergeArgs = serde_json::from_value(serde_json::json!({
            "path": "x", "branch": "feature-foo", "no_ff": true
        }))
        .unwrap();
        assert_eq!(b.no_ff, Some(true));

        // Missing branch → error.
        assert!(
            serde_json::from_value::<GitMergeArgs>(serde_json::json!({"path": "x"})).is_err()
        );
    }
}

#[cfg(test)]
mod git_token_tests {
    use super::*;

    #[test]
    fn normalize_git_host_strips_scheme_path_and_case() {
        assert_eq!(
            normalize_git_host("https://GitLab.Example.com/"),
            Ok("gitlab.example.com".to_string())
        );
        assert_eq!(
            normalize_git_host("https://gitlab.example.com/group/repo.git"),
            Ok("gitlab.example.com".to_string())
        );
        assert_eq!(
            normalize_git_host("gitlab.example.com"),
            Ok("gitlab.example.com".to_string())
        );
        assert_eq!(
            normalize_git_host("http://gitea.local:3000"),
            Ok("gitea.local:3000".to_string())
        );
    }

    #[test]
    fn normalize_git_host_rejects_junk() {
        assert!(normalize_git_host("").is_err());
        assert!(normalize_git_host("https://").is_err());
        assert!(normalize_git_host("/just/a/path").is_err());
        assert!(normalize_git_host("user@host.com").is_err());
    }

    /// The github.com rewrite is one configuration pair, the same rewrite
    /// the `-c` argument carried before the tokens left argv.
    #[test]
    fn the_github_rewrite_is_one_configuration_pair() {
        let pairs = github_token_config(&Some("ghp_abc".to_string()));
        assert_eq!(
            pairs,
            vec![(
                "url.https://x-access-token:ghp_abc@github.com/.insteadOf".to_string(),
                "https://github.com/".to_string()
            )]
        );
        assert!(github_token_config(&None).is_empty());
    }

    #[test]
    fn host_token_pairs_use_oauth2_in_a_deterministic_order() {
        let mut tokens = std::collections::BTreeMap::new();
        tokens.insert("gitlab.b.com".to_string(), "tok-b".to_string());
        tokens.insert("gitlab.a.com".to_string(), "tok-a".to_string());
        let pairs = host_token_config(&tokens);
        assert_eq!(
            pairs,
            vec![
                (
                    "url.https://oauth2:tok-a@gitlab.a.com/.insteadOf".to_string(),
                    "https://gitlab.a.com/".to_string()
                ),
                (
                    "url.https://oauth2:tok-b@gitlab.b.com/.insteadOf".to_string(),
                    "https://gitlab.b.com/".to_string()
                ),
            ]
        );
        assert!(host_token_config(&std::collections::BTreeMap::new()).is_empty());
    }
}

#[cfg(test)]
mod git_command_tests {
    use super::*;
    use std::ffi::OsStr;

    fn env_of(cmd: &tokio::process::Command) -> std::collections::BTreeMap<String, String> {
        cmd.as_std()
            .get_envs()
            .filter_map(|(k, v)| Some((k.to_string_lossy().into_owned(), v?.to_string_lossy().into_owned())))
            .collect()
    }

    /// The builder's contract: no system configuration, the global file
    /// under STATE, no prompt, the network transports only, its ssh pinned
    /// to no client configuration and the workspace key, the hooks
    /// directory pinned as the first configuration pair and the caller's
    /// pairs after it, all in the environment and none in argv.
    #[test]
    fn a_git_command_is_hardened_and_carries_its_configuration_in_the_environment() {
        let cmd = git_command_with(&[(
            "url.https://oauth2:tok@gitlab.example/.insteadOf".to_string(),
            "https://gitlab.example/".to_string(),
        )]);
        assert_eq!(cmd.as_std().get_program(), OsStr::new("git"));
        assert_eq!(cmd.as_std().get_args().count(), 0, "nothing in argv");
        let env = env_of(&cmd);
        assert_eq!(env["GIT_CONFIG_NOSYSTEM"], "1");
        assert_eq!(env["GIT_CONFIG_GLOBAL"], GIT_CONFIG_GLOBAL);
        assert_eq!(env["XDG_CONFIG_HOME"], GIT_HOOKS_DIR, "no rules from the workspace's .config");
        assert_eq!(env["GIT_TERMINAL_PROMPT"], "0");
        assert_eq!(env["GIT_ALLOW_PROTOCOL"], "https:http:ssh:git");
        assert_eq!(env["GIT_SSH_COMMAND"], git_ssh_command());
        assert!(
            git_ssh_command().starts_with(
                "ssh -F /dev/null -i /embra/workspace/.ssh/id_ed25519 -o UserKnownHostsFile=/embra/workspace/.ssh/known_hosts -o StrictHostKeyChecking=accept-new"
            ),
            "{}",
            git_ssh_command()
        );
        assert_eq!(env["GIT_CONFIG_COUNT"], "4");
        assert_eq!(env["GIT_CONFIG_KEY_0"], "core.hooksPath");
        assert_eq!(env["GIT_CONFIG_VALUE_0"], GIT_HOOKS_DIR);
        assert_eq!(env["GIT_CONFIG_KEY_1"], "url.https://oauth2:tok@gitlab.example/.insteadOf");
        assert_eq!(env["GIT_CONFIG_VALUE_1"], "https://gitlab.example/");
        assert_eq!((env["GIT_CONFIG_KEY_2"].as_str(), env["GIT_CONFIG_VALUE_2"].as_str()), ("user.useConfigOnly", "true"), "git never makes up an identity, whatever a call adds");
        assert_eq!((env["GIT_CONFIG_KEY_3"].as_str(), env["GIT_CONFIG_VALUE_3"].as_str()), ("safe.bareRepository", "explicit"), "nor takes a directory of a clone for a repository");
        let removed: Vec<String> = cmd.as_std().get_envs().filter(|(_, value)| value.is_none()).map(|(key, _)| key.to_string_lossy().into_owned()).collect();
        assert_eq!(removed, ["EMAIL", "GIT_AUTHOR_EMAIL", "GIT_AUTHOR_NAME", "GIT_COMMITTER_EMAIL", "GIT_COMMITTER_NAME"], "nor takes one from the environment");
        let plain = env_of(&git_command());
        assert_eq!(plain["GIT_CONFIG_COUNT"], "3");
        assert_eq!(plain["GIT_CONFIG_KEY_1"], "user.useConfigOnly");
        assert_eq!(plain["GIT_CONFIG_KEY_2"], "safe.bareRepository");
        assert!(!plain.contains_key("GIT_CONFIG_KEY_3"));
    }

    /// `/git-setup`'s two halves against a temporary global file: the
    /// identity written reads back, an unset one reads as empty, and a
    /// write that fails (the global path is a directory) is an error
    /// naming the key, never reported as done. Needs `git` on the host.
    #[tokio::test]
    async fn the_identity_is_written_read_back_and_a_failed_write_is_an_error() {
        let tmp = std::env::temp_dir().join(format!("embra-git-identity-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(tmp.join("hooks")).unwrap();
        let global = tmp.join("config");
        let hooks = tmp.join("hooks");
        assert_eq!(identity_in(&global, &hooks).await.unwrap(), (String::new(), String::new()));
        set_identity_in(&global, &hooks, "Embra Operator", "op@example.test").await.unwrap();
        assert_eq!(
            identity_in(&global, &hooks).await.unwrap(),
            ("Embra Operator".to_string(), "op@example.test".to_string())
        );
        std::fs::create_dir_all(tmp.join("dir-as-config")).unwrap();
        let err = set_identity_in(&tmp.join("dir-as-config"), &hooks, "x", "y").await.unwrap_err();
        assert!(err.starts_with("user.name: ") && err.len() > "user.name: ".len(), "{err}");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// `git_status` ends with the identity commits are made as, read as
    /// /git-setup reads it: set; not set, and a commit is refused until the
    /// operator sets one; or not readable (the swarm tracker's #43). Needs
    /// `git` on the host.
    #[tokio::test]
    async fn git_status_says_the_identity_commits_are_made_as() {
        let tmp = std::env::temp_dir().join(format!("embra-git-status-identity-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(tmp.join("hooks")).unwrap();
        let (global, hooks) = (tmp.join("config"), tmp.join("hooks"));
        assert_eq!(identity_said(&identity_in(&global, &hooks).await), "No identity is set for commits: a commit is refused until the operator sets one with /git-setup.");
        // git keeps the email as written: a word stands in for an address here.
        set_identity_in(&global, &hooks, "Embra Operator", "operator").await.unwrap();
        assert_eq!(identity_said(&identity_in(&global, &hooks).await), "Commits are made as Embra Operator <operator>, the identity the operator set with /git-setup.");
        assert_eq!(identity_said(&Err("user.name: bad config line 3".into())), "The identity commits are made as could not be read: user.name: bad config line 3.");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// Startup under a temporary directory: the hooks directory exists and
    /// is empty, the identity of a legacy workspace `.gitconfig` is adopted
    /// into the new global file, and the defaults are there. A second run
    /// changes nothing. Needs `git` on the host.
    #[tokio::test]
    async fn startup_adopts_the_legacy_identity_and_writes_the_defaults_under_state() {
        let tmp = std::env::temp_dir().join(format!("embra-git-config-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let legacy = tmp.join("legacy-gitconfig");
        std::fs::write(&legacy, "[user]\n\tname = Embra Operator\n\temail = op@example.test\n").unwrap();
        let dir = tmp.join("git");
        prepare_git_config_in(&dir, &legacy).await;
        assert!(dir.join("hooks").is_dir());
        assert_eq!(std::fs::read_dir(dir.join("hooks")).unwrap().count(), 0, "no hook");
        let global = dir.join("config");
        let get = |key: &str| {
            let global = global.clone();
            let hooks = dir.join("hooks");
            let key = key.to_string();
            async move {
                let out = git_command_for(&global, &hooks, &[])
                    .args(["config", "--global", "--get", &key])
                    .output()
                    .await
                    .expect("git runs");
                String::from_utf8_lossy(&out.stdout).trim().to_string()
            }
        };
        assert_eq!(get("user.name").await, "Embra Operator");
        assert_eq!(get("user.email").await, "op@example.test");
        assert_eq!(get("safe.directory").await, "*");
        assert_eq!(get("push.autoSetupRemote").await, "true");
        let before = std::fs::read_to_string(&global).unwrap();
        // The legacy file is read once: a changed name there is not adopted again.
        std::fs::write(&legacy, "[user]\n\tname = Someone Else\n").unwrap();
        prepare_git_config_in(&dir, &legacy).await;
        assert_eq!(std::fs::read_to_string(&global).unwrap(), before);
        let _ = std::fs::remove_dir_all(&tmp);
    }
}

#[cfg(test)]
mod argument_tests {
    use super::*;

    /// Embra #28: GitHub answers a repository that does not exist with the
    /// same challenge as a rejected token, so an authentication failure names
    /// the URL as the first suspect and says whether a token was offered;
    /// any other failure is git's text as it came.
    #[test]
    fn an_authentication_failure_names_the_url_as_the_first_suspect() {
        let stderr = "remote: Invalid username or token. Password authentication is not supported for Git operations.\nfatal: Authentication failed for 'https://github.com/octocat/embra-probe-does-not-exist.git/'";
        let out = clone_failure_text("https://github.com/octocat/embra-probe-does-not-exist.git", stderr, true);
        assert!(out.starts_with("git clone failed: remote: Invalid username or token."), "{out}");
        assert!(out.contains("check that 'https://github.com/octocat/embra-probe-does-not-exist.git' exists"), "{out}");
        assert!(out.contains("a stored token was offered and refused"), "{out}");
        let out = clone_failure_text("https://h/r.git", "fatal: could not read Username for 'https://h': terminal prompts disabled", false);
        assert!(out.contains("no stored token was offered"), "{out}");
        let plain = clone_failure_text("https://h/r.git", "fatal: repository 'https://h/r.git/' not found", true);
        assert_eq!(plain, "git clone failed: fatal: repository 'https://h/r.git/' not found");
    }

    /// `git_fetch` places its flags, then `--`, then the remote and the
    /// branch, and refuses an option-shaped remote or branch before git runs.
    /// A URL as the remote takes the clone validator: an option-shaped host
    /// is refused by the OS (Embra #27, where git's own check had been the
    /// only line), a well-formed URL or scp form passes, a name is a name.
    #[test]
    fn git_fetch_puts_the_flags_before_a_double_dash_and_refuses_an_option_shaped_remote_or_branch() {
        assert_eq!(git_fetch_args("origin", None, false, false).unwrap(), vec!["fetch", "--", "origin"]);
        assert_eq!(
            git_fetch_args("github", Some("main"), true, true).unwrap(),
            vec!["fetch", "--prune", "--tags", "--", "github", "main"]
        );
        assert!(git_fetch_args("--upload-pack=id", None, false, false).unwrap_err().contains("begins with '-'"));
        assert!(git_fetch_args("origin", Some("-x"), false, false).unwrap_err().contains("begins with '-'"));
        for ok in ["https://gitlab.example/o/r.git", "ssh://git@h:2222/r.git", "git@h:o/r.git"] {
            assert_eq!(git_fetch_args(ok, None, false, false).unwrap(), vec!["fetch", "--", ok], "{ok}");
        }
        let err = git_fetch_args("ssh://-oProxyCommand=id/r", None, false, false).unwrap_err();
        assert!(err.contains("names the host '-oProxyCommand=id'"), "{err}");
        let err = git_fetch_args("ssh://%2DoProxyCommand=id/r", None, false, false).unwrap_err();
        assert!(err.contains("percent-encodes its host"), "{err}");
        assert!(git_fetch_args("ext::sh -c id", None, false, false).unwrap_err().contains("remote helper"));
    }

    /// `git_log` passes its fields to git, each one argument: the count, the
    /// skip, the filters, the flags by name, the revision and the paths
    /// after `--`. Any other flag is refused, and so is a revision or a path
    /// shaped like an option: `--output` would write a file wherever git
    /// runs, outside the jail every writer shares (#7). The listing that
    /// tells whether the count cut the list asks for one more commit.
    #[test]
    fn git_log_passes_its_list_and_refuses_every_other_flag() {
        let argv = |q: GitLogArgs| git_log_argv(&q, false);
        assert_eq!(argv(GitLogArgs::default()).unwrap(), ["--oneline", "--max-count=20", "--"]);
        let asked = GitLogArgs {
            count: Some(5),
            skip: Some(10),
            author: Some("foo".into()),
            since: Some("yesterday".into()),
            revision: Some("main".into()),
            flags: Some(vec!["stat".into(), "-p".into(), "--no-merges".into()]),
            paths: Some(vec!["src/lib.rs".into()]),
            ..Default::default()
        };
        assert_eq!(argv(asked).unwrap(), ["--oneline", "--max-count=5", "--skip=10", "--author=foo", "--since=yesterday", "--stat", "--patch", "--no-merges", "main", "--", "src/lib.rs"]);
        for bad in [
            GitLogArgs { flags: Some(vec!["output=/tmp/pwned".into()]), ..Default::default() },
            GitLogArgs { flags: Some(vec!["--exec=touch /tmp/x".into()]), ..Default::default() },
            GitLogArgs { revision: Some("--output=../escape".into()), ..Default::default() },
            GitLogArgs { paths: Some(vec!["-o".into()]), ..Default::default() },
            GitLogArgs { count: Some(0), ..Default::default() },
        ] {
            let err = argv(bad).unwrap_err();
            assert!(err.starts_with("Denied:"), "{err}");
        }
        let listing = GitLogArgs { count: Some(5), format: Some("%H".into()), flags: Some(vec!["stat".into(), "all".into()]), ..Default::default() };
        assert_eq!(git_log_argv(&listing, true).unwrap(), ["--max-count=6", "--all", "HEAD", "--"]);
    }

    /// A call in the old shape, one `args` string, is refused: read as a
    /// call with no filter it would list other commits than it asked for.
    #[test]
    fn a_call_with_the_old_args_string_is_refused() {
        let err = serde_json::from_value::<GitLogArgs>(serde_json::json!({"path": "repo", "args": "-5 --stat"})).unwrap_err().to_string();
        assert!(err.contains("unknown field `args`"), "{err}");
        assert!(serde_json::from_value::<GitLogArgs>(serde_json::json!({"path": "repo", "count": 5, "flags": ["stat"]})).is_ok());
    }

    /// A value with spaces reaches git as one argument: the swarm's finding
    /// D2, where `--format=%h %H %s` was split and git refused `%H`.
    #[test]
    fn a_value_with_spaces_reaches_git_as_one_argument() {
        let asked = GitLogArgs { format: Some("%h %H %s".into()), grep: Some("the docs".into()), author: Some("Embra Operator".into()), until: Some("2 weeks ago".into()), ..Default::default() };
        assert_eq!(git_log_argv(&asked, false).unwrap(), ["--format=%h %H %s", "--max-count=20", "--author=Embra Operator", "--grep=the docs", "--until=2 weeks ago", "--"]);
    }

    /// A value that is empty is one that was not given, as an empty
    /// revision and an empty path already are. A model that fills its
    /// optional strings with `""` got `--since=` and `--format=` passed on:
    /// git lists nothing after an empty date and prints nothing for an
    /// empty format, and the tool answered its header over an empty body,
    /// which reads as a repository without commits (the second look,
    /// 2026-12-17).
    #[test]
    fn a_value_that_is_empty_was_not_given() {
        let blank = || Some(" ".to_string());
        let asked = GitLogArgs { format: Some(String::new()), grep: blank(), author: Some(String::new()), since: Some(String::new()), until: blank(), ..Default::default() };
        assert_eq!(git_log_argv(&asked, false).unwrap(), ["--oneline", "--max-count=20", "--"]);
        assert_eq!(git_log_argv(&asked, true).unwrap(), ["--max-count=21", "HEAD", "--"]);
        assert_eq!(git_log_argv(&asked, false).unwrap(), git_log_argv(&GitLogArgs::default(), false).unwrap());
        // A value's own spaces are kept.
        let asked = GitLogArgs { grep: Some(" the docs".into()), ..Default::default() };
        assert_eq!(git_log_argv(&asked, false).unwrap(), ["--oneline", "--max-count=20", "--grep= the docs", "--"]);
    }

    /// The paths go after `--`, so a path no longer in the tree is named:
    /// git took a lone word for a revision before, and `--` was refused. An
    /// empty item is no path.
    #[test]
    fn paths_go_after_a_double_dash() {
        let asked = GitLogArgs { revision: Some("v1..v2".into()), paths: Some(vec!["docs/old name.md".into(), " ".into()]), ..Default::default() };
        let argv = git_log_argv(&asked, false).unwrap();
        assert_eq!(argv[argv.len() - 3..], ["v1..v2", "--", "docs/old name.md"]);
    }

    /// git, as the host has it, with none of the host's configuration.
    fn git_in(repo: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .current_dir(repo)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args(["-c", "user.name=Test", "-c", "user.email=scratch", "-c", "commit.gpgsign=false"])
            .args(args)
            .output()
            .expect("git runs");
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    /// A root under the temporary directory with a repository `repo` in it,
    /// `commits` commits deep, commit n adding `file n.txt`.
    fn scratch_repo(name: &str, commits: usize) -> std::path::PathBuf {
        let root = std::env::temp_dir().join(format!("embra-git-repo-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let repo = root.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git_in(&repo, &["init", "-q"]);
        git_in(&repo, &["symbolic-ref", "HEAD", "refs/heads/main"]);
        for n in 0..commits {
            std::fs::write(repo.join(format!("file {n}.txt")), format!("{n}\n")).unwrap();
            git_in(&repo, &["add", "--", &format!("file {n}.txt")]);
            git_in(&repo, &["commit", "-q", "-m", &format!("commit {n}")]);
        }
        root
    }

    /// A program that leaves a mark, as a repository's configuration would
    /// name it for git to start at a status (`core.fsmonitor`).
    fn leaves(mark: &Path) -> String {
        format!("[core]\n\trepositoryformatversion = 0\n\tbare = false\n\tfsmonitor = \"touch '{}' #\"\n", mark.display())
    }

    /// What a repository's files say is not git's to act on: a clone may
    /// hold a directory with the layout of a repository (`HEAD`, `config`,
    /// `objects`, `refs`), and git would take it for one and start the
    /// program its configuration names. Such a directory is no repository to
    /// a git tool. Needs `git` on the host.
    #[tokio::test]
    async fn a_directory_of_a_clone_that_looks_like_a_repository_is_not_taken_for_one() {
        let root = scratch_repo("planted", 1);
        let (repo, mark) = (root.join("repo"), root.join("ran"));
        let planted = repo.join("docs");
        std::fs::create_dir_all(planted.join("refs")).unwrap();
        std::fs::create_dir_all(planted.join("objects")).unwrap();
        std::fs::write(planted.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::write(planted.join("config"), format!("{}\tworktree = {}\n", leaves(&mark), planted.display())).unwrap();
        let at = root.to_str().unwrap();
        let said = git_status_in(at, "repo/docs").await;
        assert!(!mark.exists(), "the repository's program ran: {said}");
        assert!(said.starts_with("git status failed:") && said.contains("safe.bareRepository"), "{said}");
        let whole = git_status_in(at, "repo").await;
        assert!(whole.contains("On branch main") && !mark.exists(), "the repository itself is read: {whole}");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// git reads attributes and ignore rules of the user's from
    /// `$XDG_CONFIG_HOME/git` or `~/.config/git`, and `HOME` is the
    /// workspace: a clone or a move can put a whole `.config` there, past the
    /// fence on `.config/git` itself. `* -diff` in it had every change in
    /// every repository shown as a binary file's. git is told to look in a
    /// directory no tool writes. Needs `git` on the host.
    #[tokio::test]
    async fn git_takes_no_rules_from_a_configuration_directory_in_the_workspace() {
        let root = scratch_repo("rules", 1);
        let repo = root.join("repo");
        std::fs::create_dir_all(root.join(".config/git")).unwrap();
        std::fs::write(root.join(".config/git/attributes"), "* -diff\n").unwrap();
        std::fs::write(root.join(".config/git/ignore"), "*.txt\n").unwrap();
        std::fs::write(repo.join("file 0.txt"), "changed\n").unwrap();
        std::fs::write(repo.join("new.txt"), "new\n").unwrap();
        let ran = |args: &'static [&'static str]| {
            let mut cmd = git_command_for(&root.join("global"), &root.join("hooks"), &[]);
            cmd.env("HOME", &root).current_dir(&repo).args(args);
            async move { String::from_utf8_lossy(&cmd.output().await.expect("git runs").stdout).into_owned() }
        };
        let diff = ran(&["diff"]).await;
        assert!(diff.contains("+changed") && !diff.contains("Binary files"), "{diff}");
        assert!(ran(&["status", "--porcelain"]).await.contains("?? new.txt"));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// `git mv` checks no name it writes, git's own directory among them: a
    /// file moved to `.git/commondir` has the next git read its
    /// configuration from where that file says. Both ends go through the
    /// fence of the file tools, a link into `.git` too; a rename inside the
    /// tree is git's. Needs `git` on the host.
    #[tokio::test]
    async fn git_mv_moves_nothing_into_gits_own_directory_or_out_of_the_workspace() {
        let root = scratch_repo("mv", 2);
        let (repo, mark) = (root.join("repo"), root.join("ran"));
        std::fs::create_dir_all(repo.join("evil/objects")).unwrap();
        std::fs::create_dir_all(repo.join("evil/refs")).unwrap();
        std::fs::write(repo.join("evil/config"), leaves(&mark)).unwrap();
        std::fs::write(repo.join("payload"), "../evil\n").unwrap();
        std::os::unix::fs::symlink(".git", repo.join("inside")).unwrap();
        git_in(&repo, &["add", "--", "payload"]);
        git_in(&repo, &["commit", "-q", "-m", "payload"]);
        let at = root.to_str().unwrap();
        for (into, why) in [
            (".git/commondir", ".git directory"),
            (".git", ".git directory"),
            ("./.git/commondir", ".git directory"),
            ("inside/commondir", ".git directory"),
            ("inside", ".git directory"),
            ("evil/../.git/commondir", "'..' component"),
        ] {
            let said = git_mv_in(at, "repo", "payload", into).await;
            assert!(said.starts_with("Denied:") && said.contains(why), "{into}: {said}");
            assert!(repo.join("payload").is_file() && !repo.join(".git/commondir").exists(), "{into}");
        }
        let _ = git_status_in(at, "repo").await;
        assert!(!mark.exists(), "the program ran");
        let beside = root.with_extension("outside");
        for (into, why) in [("../../elsewhere", "'..' component"), (beside.to_str().unwrap(), "outside")] {
            let out = git_mv_in(at, "repo", "payload", into).await;
            assert!(out.starts_with("Denied:") && out.contains(why), "{into}: {out}");
        }
        let absolute = repo.join(".git/commondir");
        assert!(git_mv_in(at, "repo", "payload", absolute.to_str().unwrap()).await.starts_with("Denied:"));

        let named = git_mv_in(at, "repo", "file 0.txt", "File 0.txt").await;
        assert!(named.starts_with("git mv: file 0.txt → File 0.txt in "), "{named}");
        assert!(repo.join("File 0.txt").is_file() && !repo.join("file 0.txt").exists());
        std::fs::create_dir_all(repo.join("sub")).unwrap();
        let into = git_mv_in(at, "repo", "file 1.txt", "sub").await;
        assert!(into.starts_with("git mv: ") && repo.join("sub/file 1.txt").is_file(), "{into}");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The log says when its count cut the list and how to page on, and a
    /// list the count did not cut says nothing more; a path that is no
    /// longer in the tree lists the commits that touched it.
    #[tokio::test]
    async fn the_log_says_when_its_count_cut_it() {
        let root = scratch_repo("log-cut", 3);
        let at = root.to_str().unwrap().to_string();
        let log = |q: GitLogArgs| {
            let at = at.clone();
            async move { git_log_in(&at, &GitLogArgs { path: "repo".into(), ..q }).await }
        };
        let two = log(GitLogArgs { count: Some(2), ..Default::default() }).await;
        assert!(two.contains("commit 2") && two.contains("commit 1") && !two.contains("commit 0"), "{two}");
        assert!(two.ends_with("\n[cut here: 2 commits are shown and more match; skip 2 shows the next]"), "{two}");
        let rest = log(GitLogArgs { count: Some(2), skip: Some(2), ..Default::default() }).await;
        assert!(rest.contains("commit 0") && !rest.contains("[cut here"), "{rest}");
        let middle = log(GitLogArgs { count: Some(1), skip: Some(1), ..Default::default() }).await;
        assert!(middle.contains("commit 1") && middle.ends_with("[cut here: 1 commit is shown and more match; skip 2 shows the next]"), "{middle}");
        let all = log(GitLogArgs { count: Some(3), ..Default::default() }).await;
        assert!(!all.contains("[cut here"), "{all}");

        git_in(&root.join("repo"), &["rm", "-q", "--", "file 0.txt"]);
        git_in(&root.join("repo"), &["commit", "-q", "-m", "remove 0"]);
        let gone = log(GitLogArgs { paths: Some(vec!["file 0.txt".into()]), ..Default::default() }).await;
        assert!(gone.contains("remove 0") && gone.contains("commit 0") && !gone.contains("commit 1"), "{gone}");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// `git_status` says the branch, its upstream and how far apart they
    /// are, then the changes: the swarm's finding D15, where it said the
    /// changes alone. A clean tree says it is clean and where it stands.
    #[tokio::test]
    async fn the_status_names_the_branch_and_how_far_it_is_from_its_upstream() {
        let root = scratch_repo("status", 1);
        let repo = root.join("repo");
        let shown = std::fs::canonicalize(&repo).unwrap().display().to_string();
        let at = root.to_str().unwrap().to_string();
        let status = || {
            let at = at.clone();
            async move { git_status_in(&at, "repo").await }
        };
        assert_eq!(status().await, format!("Working tree clean at {shown}. On branch main, with no upstream."));
        git_in(&repo, &["branch", "other"]);
        git_in(&repo, &["branch", "-q", "--set-upstream-to=other"]);
        assert_eq!(status().await, format!("Working tree clean at {shown}. On branch main, even with other (as of the last fetch)."));
        let commit = |name: &str| {
            std::fs::write(repo.join(format!("{name}.txt")), "x\n").unwrap();
            git_in(&repo, &["add", "--", &format!("{name}.txt")]);
            git_in(&repo, &["commit", "-q", "-m", name]);
        };
        commit("ahead");
        git_in(&repo, &["checkout", "-q", "other"]);
        commit("behind one");
        commit("behind two");
        git_in(&repo, &["checkout", "-q", "main"]);
        std::fs::write(repo.join("new.txt"), "n\n").unwrap();
        assert_eq!(status().await, format!("=== git status ({shown}) ===\nOn branch main, 1 commit ahead of other and 2 behind it (as of the last fetch).\n?? new.txt"));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A name that is a file's is no branch: git restored the file, and what
    /// was changed in it and not staged was gone. A branch is switched to, one
    /// that the remote alone has as well.
    #[tokio::test]
    async fn a_checkout_of_a_files_name_leaves_the_file_as_it_is() {
        let root = scratch_repo("checkout", 1);
        let (repo, at) = (root.join("repo"), root.to_str().unwrap().to_string());
        git_in(&repo, &["branch", "other"]);
        let file = repo.join("file 0.txt");
        std::fs::write(&file, "not staged\n").unwrap();
        for name in ["file 0.txt", "."] {
            let said = git_checkout_in(&at, "repo", name).await;
            assert!(said.starts_with("git checkout failed: "), "{name}: {said}");
            assert_eq!(std::fs::read_to_string(&file).unwrap(), "not staged\n", "{name}");
        }
        let said = git_checkout_in(&at, "repo", "other").await;
        assert!(said.starts_with("Checked out 'other'"), "{said}");
        assert_eq!(git_in(&repo, &["branch", "--show-current"]).trim(), "other");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "not staged\n", "a switch keeps what is not in its way");
        // A clone has the other branches as the remote's.
        git_in(&root, &["clone", "-q", repo.to_str().unwrap(), "copy"]);
        let said = git_checkout_in(&at, "copy", "main").await;
        assert!(said.starts_with("Checked out 'main'"), "{said}");
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// The stored token goes before the brain's variable, which is the copy
    /// on STATE: where that could not be written it is the token before. One
    /// that is removed is gone from both.
    #[tokio::test]
    async fn the_stored_github_token_goes_first() {
        let (_server, mem, db) = crate::db::mem::MemDb::start().await;
        let config = |token: serde_json::Value| serde_json::json!({"_id": "config", "name": "Embra", "api_key": "", "timezone": "UTC", "deployment_mode": "", "created_at": "", "version": "", "github_token": token});
        mem.put("config.system", config(serde_json::json!("the-stored-one")));
        // SAFETY: no other test reads this variable for its value.
        unsafe { std::env::set_var("GITHUB_TOKEN", "the-one-before") };
        assert_eq!(resolve_github_token(&db).await.unwrap().as_deref(), Some("the-stored-one"));
        mem.put("config.system", config(serde_json::Value::Null));
        assert_eq!(resolve_github_token(&db).await.unwrap().as_deref(), Some("the-one-before"), "a development host's");
        mem.fail("config.system", true);
        assert!(resolve_github_token(&db).await.is_err());
        unsafe { std::env::remove_var("GITHUB_TOKEN") };
    }

    /// The first line of a short status, said in words, in each of its
    /// shapes.
    #[test]
    fn the_branch_line_is_said_in_words() {
        for (head, said) in [
            ("main", "On branch main, with no upstream."),
            ("No commits yet on main", "On branch main, with no commits yet."),
            ("HEAD (no branch)", "HEAD is detached: on no branch."),
            ("main...origin/main", "On branch main, even with origin/main (as of the last fetch)."),
            ("main...origin/main [ahead 2]", "On branch main, 2 commits ahead of origin/main (as of the last fetch)."),
            ("main...origin/main [behind 1]", "On branch main, 1 commit behind origin/main (as of the last fetch)."),
            ("topic...origin/topic [gone]", "On branch topic, whose upstream origin/topic is gone."),
        ] {
            assert_eq!(branch_said(head), said, "{head}");
        }
    }

    /// A fetch that moved no ref says that nothing is new, though git wrote
    /// a line for the branch it was named (the swarm's finding D17); one
    /// that moved a ref says git's lines alone; refs git did not list are
    /// judged by whether git said anything. The refs read are the remote's
    /// tracking branches and the tags.
    #[tokio::test]
    async fn a_fetch_that_moved_nothing_says_so() {
        let refs = |list: &[(&str, &str)]| Some(list.iter().map(|(name, at)| (name.to_string(), at.to_string())).collect::<Vec<_>>());
        let named = " * branch            main       -> FETCH_HEAD";
        let held = refs(&[("refs/remotes/origin/main", "aaaa")]);
        assert_eq!(fetch_said("origin", "/r", false, held.clone(), held.clone(), named), format!("Fetched origin in /r: nothing new, its remote-tracking refs and the tags are as they were.\n{named}"));
        let moved = refs(&[("refs/remotes/origin/main", "bbbb")]);
        assert_eq!(fetch_said("origin", "/r", false, held, moved, "   aaaa..bbbb  main -> origin/main"), "Fetched origin in /r:\n   aaaa..bbbb  main -> origin/main");
        assert_eq!(fetch_said("origin", "/r", false, None, None, ""), "Fetched origin in /r: nothing new, its remote-tracking refs and the tags are as they were.");

        let root = scratch_repo("fetched-refs", 1);
        let repo = root.join("repo");
        git_in(&repo, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
        git_in(&repo, &["update-ref", "refs/remotes/mirror/main", "HEAD"]);
        git_in(&repo, &["tag", "v1"]);
        let head = git_in(&repo, &["rev-parse", "HEAD"]).trim().to_string();
        let listed = fetched_refs(repo.to_str().unwrap(), "origin").await.unwrap();
        assert_eq!(listed, [("refs/remotes/origin/main".to_string(), head.clone()), ("refs/tags/v1".to_string(), head)], "another remote's refs are not this fetch's");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A fetch from a URL says that what it fetched is in FETCH_HEAD alone:
    /// a URL has no remote-tracking ref (the swarm read a branch fetch as
    /// moving nothing, D8).
    #[test]
    fn a_url_fetch_says_it_moved_no_tracking_ref() {
        assert!(remote_is_url("https://git.example/r.git") && remote_is_url("git@host:r.git") && !remote_is_url("origin") && !remote_is_url("upstream/x"));
        assert_eq!(
            fetch_said("https://git.example/r.git", "/r", true, None, None, " * branch main -> FETCH_HEAD"),
            "Fetched https://git.example/r.git in /r: a URL has no remote-tracking ref, so what was fetched is in FETCH_HEAD alone.\n * branch main -> FETCH_HEAD"
        );
    }

    /// The tools' own git, with no identity in its configuration (no
    /// global file is there off the OS) and none taken from the
    /// environment, refuses to commit and to make a merge commit rather
    /// than make one up (the swarm's findings D24/D25); the answer names
    /// `/git-setup` and keeps git's words. Any other failure is said as git
    /// said it.
    #[tokio::test]
    async fn a_commit_without_an_identity_names_git_setup() {
        let root = scratch_repo("commit-identity", 1);
        let repo = root.join("repo");
        let at = root.to_str().unwrap();
        std::fs::write(repo.join("a.txt"), "a\n").unwrap();
        git_in(&repo, &["add", "--", "a.txt"]);
        let said = git_commit_in(at, "repo", "first").await;
        let named = "failed: no name and email are set for git here; the operator sets them with /git-setup. git said: ";
        assert!(said.starts_with(&format!("git commit {named}")) && said.contains("auto-detection is disabled"), "{said}");

        git_in(&repo, &["commit", "-q", "-m", "a"]);
        git_in(&repo, &["checkout", "-q", "-b", "topic"]);
        std::fs::write(repo.join("b.txt"), "b\n").unwrap();
        git_in(&repo, &["add", "--", "b.txt"]);
        git_in(&repo, &["commit", "-q", "-m", "b"]);
        git_in(&repo, &["checkout", "-q", "main"]);
        let merged = git_merge_in(at, "repo", "topic", true).await;
        assert!(merged.starts_with(&format!("git merge {named}")), "{merged}");
        assert_eq!(without_identity("git commit", "nothing to commit, working tree clean"), None);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// `git_add` and `git_rm` take each path whole: a name with a space is
    /// one path, as git takes it (they split their one string on
    /// whitespace before). A call that names no path is refused.
    #[tokio::test]
    async fn git_add_and_git_rm_take_each_path_whole() {
        let root = scratch_repo("add-rm", 1);
        let repo = root.join("repo");
        std::fs::write(repo.join("a b.txt"), "x\n").unwrap();
        let at = root.to_str().unwrap();
        let added = git_add_in(at, "repo", &["a b.txt".to_string()]).await;
        assert!(added.starts_with("Staged files in ") && added.ends_with(": a b.txt"), "{added}");
        let removed = git_rm_in(at, "repo", &["file 0.txt".to_string()]).await;
        assert!(removed.starts_with("Removed and staged in "), "{removed}");
        assert_eq!(git_in(&repo, &["diff", "--cached", "--name-status"]), "A\ta b.txt\nD\tfile 0.txt\n");
        assert_eq!(git_add_in(at, "repo", &[]).await, "Denied: git_add's files names at least one path (\".\" stages everything).");
        assert_eq!(git_rm_in(at, "repo", &[]).await, "Denied: git_rm's files names at least one path.");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The refusal comes before git runs: nothing is written where the flag
    /// pointed, whether or not the repository exists.
    #[tokio::test]
    async fn a_git_log_output_flag_is_refused_and_writes_nothing() {
        let target = std::env::temp_dir().join(format!("embra-git-log-pwned-{}", std::process::id()));
        let _ = std::fs::remove_file(&target);
        let out = git_log(&GitLogArgs { path: "repo".into(), flags: Some(vec![format!("output={}", target.display())]), ..Default::default() }).await;
        assert!(out.starts_with("Denied:"), "{out}");
        assert!(!target.exists());
        let out = git_log(&GitLogArgs { path: "repo".into(), revision: Some("--output=../escape".into()), ..Default::default() }).await;
        assert!(out.starts_with("Denied:"), "{out}");
    }

    /// The transports pass; a command (`ext::`), a file, a local path and an
    /// option-shaped token are refused before git runs (#56).
    #[test]
    fn validate_clone_url_accepts_the_transports_and_refuses_commands_files_and_options() {
        for ok in [
            "https://github.com/o/r.git",
            "http://h/r",
            "git://h/r",
            "ssh://git@h/r.git",
            "ssh://git@h:2222/r.git",
            "ssh://[::1]:22/r",
            "git@github.com:o/r.git",
            "host:path/r",
            "git@host:/srv/repo.git",
            "host:/abs/r",
        ] {
            assert!(validate_clone_url(ok).is_ok(), "{ok}");
        }
        for bad in [
            "ext::sh -c id",
            "fd::17",
            "--upload-pack=touch /tmp/x",
            "-x",
            "file:///etc",
            "FILE://etc",
            "/embra/state",
            "./here",
            "~/x",
            "plain-name",
            // An option-shaped user, host or port in the authority: the live
            // check of 2026-10-23 found git's own "strange hostname" refusal
            // was the only line.
            "ssh://-oProxyCommand=id/r",
            "ssh://-oProxyCommand=id@h/r",
            "ssh://git@-h/r",
            "ssh://h:-1/r",
            "https://-h/r",
            "git@-h:o/r.git",
            // A percent-encoded dash passes a prefix test and reaches git
            // decoded (Embra #27): any `%` in the authority is refused.
            "ssh://%2DoProxyCommand=id/r",
            "ssh://%2doProxyCommand=id@h/r",
            "https://h%2D/r",
            "ssh://h:%2D1/r",
            "git@h%2D:o/r.git",
        ] {
            let err = validate_clone_url(bad).unwrap_err();
            assert!(err.starts_with("Denied:"), "{bad}: {err}");
        }
        let err = validate_clone_url("ssh://%2DoProxyCommand=id/r").unwrap_err();
        assert!(err.contains("percent-encodes its host '%2DoProxyCommand=id'"), "{err}");
        let err = validate_clone_url("ssh://-oProxyCommand=id/r").unwrap_err();
        assert!(err.contains("names the host '-oProxyCommand=id'"), "{err}");
        let err = validate_clone_url("ssh://-oProxyCommand=id@h/r").unwrap_err();
        assert!(err.contains("names the user '-oProxyCommand=id'"), "{err}");
        let err = validate_clone_url("ssh://h:-1/r").unwrap_err();
        assert!(err.contains("names the port '-1'"), "{err}");
    }

    /// Every model-supplied positional of the git family is refused when it
    /// begins with `-`, before git runs (the repository need not exist).
    #[tokio::test]
    async fn option_shaped_positionals_are_refused_before_git_runs() {
        let db = WardsonDbClient::from_url("http://127.0.0.1:1");
        let cases = [
            ("checkout", git_checkout("repo", "-b").await),
            ("merge", git_merge("repo", "--abort", false).await),
            ("branch delete", git_branch("repo", GitBranchAction::Delete, Some("-D"), None, false).await),
            ("branch base", git_branch("repo", GitBranchAction::Delete, Some("main"), Some("-x"), false).await),
            ("branch forced base", git_branch("repo", GitBranchAction::Delete, Some("main"), Some("-x"), true).await),
            ("branch create", git_branch("repo", GitBranchAction::Create, Some("-d"), None, false).await),
            ("add", git_add("repo", &["--all".to_string()]).await),
            ("rm", git_rm("repo", &["-r".to_string()]).await),
            ("log revision", git_log(&GitLogArgs { path: "repo".into(), revision: Some("-x".into()), ..Default::default() }).await),
            ("log path", git_log(&GitLogArgs { path: "repo".into(), paths: Some(vec!["-x".into()]), ..Default::default() }).await),
            ("mv", git_mv("repo", "-k", "x").await),
            ("clone", git_clone(&db, "--upload-pack=id", None).await),
            ("fetch", git_fetch(&db, "repo", "ssh://-oProxyCommand=id/r", None, false, false).await),
        ];
        for (what, out) in cases {
            assert!(out.starts_with("Denied:"), "{what}: {out}");
        }
    }

    /// A create or a delete without a name is refused before the directory
    /// is resolved (the repository need not exist).
    #[tokio::test]
    async fn git_branch_needs_a_name_to_create_or_delete() {
        assert_eq!(
            git_branch("repo", GitBranchAction::Create, None, None, false).await,
            "git_branch action=Create requires a name."
        );
        assert_eq!(
            git_branch("repo", GitBranchAction::Delete, None, None, true).await,
            "git_branch action=Delete requires a name."
        );
    }
}
