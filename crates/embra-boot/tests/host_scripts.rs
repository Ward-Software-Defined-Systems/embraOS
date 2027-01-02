//! The host's scripts that seed a disk image and that take Buildroot's tree,
//! run on stand-in directories with stand-in programs in front of the PATH:
//! what a stand-in is asked to do goes into a log, and nothing of this
//! machine is touched.
#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

fn repo() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..").canonicalize().unwrap()
}

/// A stand-in host: a directory of programs, a log of what they were asked,
/// and a place for the scripts' own temporary directories.
struct Host {
    root: PathBuf,
}

impl Host {
    fn new(name: &str) -> Host {
        let root = std::env::temp_dir().join(format!("embra-host-scripts-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for dir in ["bin", "tmp"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        let host = Host { root: root.canonicalize().unwrap() };
        host.program("sudo", "exec \"$@\"");
        // A disk whose five partitions are where the layout has them, one after another.
        host.program("partx", "printf '2048 100 esp\\n4096 100 rootfs_a\\n8192 100 rootfs_b\\n12288 100 state\\n16384 100 data\\n'");
        host.program("pgrep", "exit 1");
        host.program("mountpoint", "exit 1");
        host.program("mkfs.ext4", &host.logged("mkfs.ext4", "\"$@\""));
        host.program("mount", &host.logged("mount", "\"$@\" \"in $(stat -c %a \"$(dirname \"${@: -1}\")\")\""));
        // Stands for a parser that takes every certificate: the scripts' own rules are what is read here.
        host.program("openssl", "case \"$*\" in *-subject*) echo 'subject=CN = stand-in';; *-enddate*) echo 'notAfter=then';; *-fingerprint*) echo 'sha256 Fingerprint=AA';; *-text*) echo 'CA:TRUE';; esac");
        host.write("disk.img", &vec![0u8; 64 * 1024]);
        host
    }

    fn logged(&self, name: &str, args: &str) -> String {
        format!("echo {name} {args} >> '{}'", self.root.join("asked").display())
    }

    fn program(&self, name: &str, body: &str) {
        let file = self.root.join("bin").join(name);
        std::fs::write(&file, format!("#!/bin/bash\n{body}\n")).unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn without_program(&self, name: &str) {
        std::fs::remove_file(self.root.join("bin").join(name)).unwrap();
    }

    fn write(&self, path: &str, bytes: &[u8]) -> String {
        let file = self.root.join(path);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, bytes).unwrap();
        file.to_str().unwrap().to_string()
    }

    fn path(&self, path: &str) -> String {
        self.root.join(path).to_str().unwrap().to_string()
    }

    /// Runs bash with the stand-ins in front: whether it ended well, and all it said.
    fn bash(&self, args: &[&str]) -> (bool, String) {
        let out = Command::new("bash")
            .args(args)
            .current_dir(&self.root)
            .env("PATH", format!("{}:/usr/bin:/bin:/usr/sbin:/sbin", self.path("bin")))
            .env("TMPDIR", self.path("tmp"))
            .env_remove("EMBRAOS_IMAGE")
            .env_remove("EMBRAOS_ROOT")
            .output()
            .expect("bash runs the script");
        (out.status.success(), format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr)))
    }

    /// `seed-state.sh` on the stand-in disk, with what it asked the programs for.
    fn seed(&self, args: &[&str]) -> (bool, String, String) {
        let _ = std::fs::remove_file(self.root.join("asked"));
        let script = repo().join("scripts/seed-state.sh");
        let mut all = vec![script.to_str().unwrap().to_string(), "--image".into(), self.path("disk.img")];
        all.extend(args.iter().map(|a| a.to_string()));
        let (ok, said) = self.bash(&all.iter().map(String::as_str).collect::<Vec<_>>());
        (ok, said, std::fs::read_to_string(self.root.join("asked")).unwrap_or_default())
    }

    /// Every file the script copied, by its path under the mount point.
    fn copied(&self) -> Vec<String> {
        fn walk(dir: &Path, under: &Path, found: &mut Vec<String>) {
            for entry in std::fs::read_dir(dir).unwrap().flatten() {
                if entry.path().is_dir() { walk(&entry.path(), under, found) } else { found.push(entry.path().strip_prefix(under).unwrap().iter().skip(2).collect::<PathBuf>().to_str().unwrap().to_string()) }
            }
        }
        let mut found = Vec::new();
        walk(&self.root.join("tmp"), &self.root.join("tmp"), &mut found);
        found.sort();
        found
    }

    /// Gives the disk's STATE the two bytes an ext4 filesystem is known by.
    fn state_is_ext4(&self) {
        use std::os::unix::fs::FileExt;
        std::fs::OpenOptions::new().write(true).open(self.root.join("disk.img")).unwrap().write_all_at(&[0x53, 0xef], 12288 * 512 + 1080).unwrap();
    }

    fn empty_tmp(&self) {
        let _ = std::fs::remove_dir_all(self.root.join("tmp"));
        std::fs::create_dir_all(self.root.join("tmp")).unwrap();
    }

    /// A VM of this host that has `file` open, whose command line says
    /// nothing of it, and `pgrep` names it. It ends with what is returned.
    fn vm(&self, file: &str) -> Vm {
        self.program("qemu-system-x86_64", &format!("exec 7<'{file}'; echo up; read gone"));
        // Started through its interpreter, as the kernel starts a script: the command line is the same, and a file
        // that was written a moment ago is only read. Run by its own name it can be refused as busy, when another
        // test's child was forked while this file was still open for writing (seen once, under load).
        let mut child = Command::new("/bin/bash").arg(self.root.join("bin/qemu-system-x86_64")).args(["-m", "4G"]).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
        std::io::Read::read_exact(child.stdout.as_mut().unwrap(), &mut [0u8; 3]).unwrap();
        self.program("pgrep", &format!("echo {}", child.id()));
        Vm(child)
    }

    /// `embraos-backup.sh` (or its Mac wrapper) on the stand-in disk: whether it ended well, what it said, what it asked for.
    fn backup(&self, script: &str, command: &str) -> (bool, String, String) {
        let _ = std::fs::remove_file(self.root.join("asked"));
        let (disk, backups) = (self.path("disk.img"), self.path("backups"));
        let line = format!("export EMBRAOS_BACKUP_DIR='{backups}'; unset SUDO_USER; echo y | bash '{}' --image '{disk}' {command}", repo().join("scripts").join(script).display());
        let (ok, said) = self.bash(&["-c", &line]);
        (ok, said, std::fs::read_to_string(self.root.join("asked")).unwrap_or_default())
    }

    /// The directories that backups made.
    fn backups(&self) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(self.root.join("backups")).into_iter().flatten().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        names.sort();
        names
    }
}

struct Vm(std::process::Child);

impl Drop for Vm {
    fn drop(&mut self) {
        drop(self.0.stdin.take());
        let _ = self.0.wait();
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn block(kind: &str) -> String {
    format!("-----BEGIN {kind}-----\nAAAA\n-----END {kind}-----\n")
}

/// The files no machine is given, each with a word of its refusal.
fn unfit() -> Vec<(&'static str, Vec<u8>, &'static str)> {
    let key = format!("{} KEY", "PRIVATE");
    vec![
        ("rootCA-key.pem", block(&key).into_bytes(), "carries a private key"),
        ("both.pem", format!("{}{}", block("CERTIFICATE"), block(&format!("RSA {key}"))).into_bytes(), "carries a private key"),
        ("list.crt", format!("{}{}", block("CERTIFICATE"), block("X509 CRL")).into_bytes(), "a PEM block that is not a certificate"),
        ("half.pem", b"-----BEGIN CERTIFICATE-----\nAAAA\n".to_vec(), "is not a PEM certificate file"),
        ("large.pem", vec![b'x'; 1_048_577], "the OS reads no certificate file over 1048576"),
        ("a name.pem", block("CERTIFICATE").into_bytes(), "letters, digits, dots, dashes and underscores"),
    ]
}

/// A folder of certificates is held to one set of rules, whoever hands it to
/// a machine: the image build (`Imported_CAs/`) and `seed-state.sh --ca-dir`.
/// A private key, alone or beside a certificate, is what both exist to keep
/// out. A file the seeding script does not copy is no matter of its.
#[test]
fn a_private_key_reaches_no_machine_by_the_build_nor_by_the_seeding_script() {
    let host = Host::new("cas");
    let lib = repo().join("scripts/lib/imported-cas.sh");
    for (name, bytes, word) in unfit() {
        let _ = std::fs::remove_dir_all(host.root.join("Imported_CAs"));
        host.write("Imported_CAs/good.pem", block("CERTIFICATE").as_bytes());
        host.write(&format!("Imported_CAs/{name}"), &bytes);
        let root = host.path("");
        let (ok, said) = host.bash(&["-c", "source \"$1\"; imported_cas_check \"$2\" openssl", "--", lib.to_str().unwrap(), root.trim_end_matches('/')]);
        assert!(!ok && said.contains(word) && said.contains(name) && said.contains("nothing is built"), "the build, {name}: {said}");
        let folder = host.path("Imported_CAs");
        let (ok, said, asked) = host.seed(&["--wipe", "state,data", "--yes", "--ca-dir", &folder]);
        assert!(!ok && said.contains(word) && said.contains(name), "the seeding script, {name}: {said}");
        assert_eq!((asked.as_str(), host.copied()), ("", vec![]), "{name}: nothing was wiped, mounted or copied");
    }
    // The folder without them is taken by both, and the seeding script leaves what it does not copy alone.
    let _ = std::fs::remove_dir_all(host.root.join("Imported_CAs"));
    let folder = host.path("Imported_CAs");
    host.write("Imported_CAs/good.pem", block("CERTIFICATE").as_bytes());
    host.write("Imported_CAs/other.crt", block("CERTIFICATE").as_bytes());
    let root = host.path("");
    let (ok, said) = host.bash(&["-c", "source \"$1\"; imported_cas_check \"$2\" openssl", "--", lib.to_str().unwrap(), root.trim_end_matches('/')]);
    assert!(ok && said.contains("2 certificate(s) in 2 file(s)"), "{said}");
    host.write("Imported_CAs/notes.txt", b"mine");
    let (ok, said, asked) = host.seed(&["--ca-dir", &folder]);
    assert!(ok, "{said}");
    assert!(said.contains("Done: 2 file(s)."), "{said}");
    assert_eq!(asked.lines().count(), 2, "STATE and DATA are mounted: {asked}");
    assert_eq!(host.copied(), ["ca-certificates/good.pem", "ca-certificates/other.crt"]);
}

/// Everything a run is to copy is looked at before the first partition is
/// wiped: a flag that names the wrong thing leaves the image as it was. The
/// release signing key is a public key and nothing else of PEM.
#[test]
fn nothing_is_wiped_before_everything_that_is_to_be_copied_was_looked_at() {
    let host = Host::new("inputs");
    std::fs::create_dir_all(host.root.join("empty")).unwrap();
    let empty = host.path("empty");
    let key = format!("{} KEY", "PRIVATE");
    let public = host.write("release.pub", format!("# mine\n{}", block("PUBLIC KEY")).as_bytes());
    let pair = host.write("pair.pem", format!("{}{}", block("PUBLIC KEY"), block(&key)).as_bytes());
    let mixed = host.write("mixed.pem", format!("{}{}", block("PUBLIC KEY"), block("CERTIFICATE")).as_bytes());
    let cut = host.write("cut.pem", b"-----BEGIN PUBLIC KEY-----\nAAAA\n");
    for (flag, value, word) in [
        ("--phase0-data", "/nonexistent/phase0", "is not a directory"),
        ("--phase0-data", empty.as_str(), "has no wardsondb/ subdirectory"),
        ("--import-dir", &empty, "has no *.graph.json files"),
        ("--seed-dir", &empty, "has no *.knowledge.json files"),
        ("--ca-dir", &empty, "has no *.pem or *.crt files"),
        ("--ca-dir", "/nonexistent/cas", "has no *.pem or *.crt files"),
        ("--update-key", "/nonexistent/key.pub", "is not a PEM public key"),
        ("--update-key", &pair, "carries a private key"),
        ("--update-key", &mixed, "is not a PEM public key"),
        ("--update-key", &cut, "is not a PEM public key"),
    ] {
        let (ok, said, asked) = host.seed(&["--wipe", "state,data", "--yes", flag, value]);
        assert!(!ok && said.contains(word) && said.contains(flag), "{flag} {value}: {said}");
        assert_eq!((asked.as_str(), host.copied()), ("", vec![]), "{flag} {value}: nothing was wiped, mounted or copied");
    }
    // A database that is smaller than DATA (1000 KiB here) and larger than what a filesystem on it has to give, by itself or
    // through a link; and one that is not read whole.
    host.program("partx", "printf '2048 100 esp\\n4096 100 rootfs_a\\n8192 100 rootfs_b\\n12288 100 state\\n16384 2000 data\\n'");
    host.write("phase0/wardsondb/segment", &vec![1u8; 940 * 1024]);
    std::fs::create_dir_all(host.root.join("linked")).unwrap();
    std::os::unix::fs::symlink(host.root.join("phase0/wardsondb"), host.root.join("linked/wardsondb")).unwrap();
    for phase0 in ["phase0", "linked"] {
        let (ok, said, asked) = host.seed(&["--wipe", "state,data", "--yes", "--phase0-data", &host.path(phase0)]);
        assert!(!ok && said.contains("does not fit on DATA") && said.contains("nothing was changed"), "{phase0}: {said}");
        assert_eq!((asked.as_str(), host.copied()), ("", vec![]));
    }
    host.program("du", "echo 'du: a stand-in reads nothing' >&2; exit 1");
    let (ok, said, asked) = host.seed(&["--wipe", "state,data", "--yes", "--phase0-data", &host.path("phase0")]);
    assert!(!ok && said.contains("could not be read whole") && said.contains("nothing was changed"), "{said}");
    assert_eq!((asked.as_str(), host.copied()), ("", vec![]));
    std::fs::remove_file(host.root.join("bin/du")).unwrap();
    // What a DATA that is not wiped has left is seen once it is mounted, and the run says what is wiped by then.
    host.state_is_ext4();
    host.write("phase0/wardsondb/segment", &vec![1u8; 400 * 1024]);
    host.program("df", "printf 'Filesystem 1024-blocks Used Available Capacity Mounted on\\nstand-in 1000 990 10 99%% /\\n'");
    let (ok, said, asked) = host.seed(&["--wipe", "state", "--yes", "--phase0-data", &host.path("phase0")]);
    assert!(!ok && said.contains("does not fit on DATA") && said.contains("what --wipe names (state) is wiped already") && asked.contains("\nmkfs.ext4"), "{said}\n{asked}");
    std::fs::remove_file(host.root.join("bin/df")).unwrap();
    host.empty_tmp();
    // An image one of whose partitions is encrypted.
    for (name, sector) in [("state", 12288), ("data", 16384)] {
        let mut disk = vec![0u8; (16384 + 100) * 512];
        disk[sector * 512..sector * 512 + 6].copy_from_slice(b"LUKS\xba\xbe");
        host.write("disk.img", &disk);
        for wiped in ["state", "data"] {
            let (ok, said, asked) = host.seed(&["--wipe", wiped, "--yes"]);
            assert!(!ok && said.contains(&format!("partition '{name}' is encrypted (LUKS2)")) && said.contains("nothing was changed"), "{said}");
            assert_eq!(asked, "", "{name} is encrypted, {wiped} was to be wiped");
        }
    }
    host.write("disk.img", &vec![0u8; 64 * 1024]);
    host.state_is_ext4();
    let (ok, said, asked) = host.seed(&["--wipe", "state", "--yes", "--update-key", &public]);
    assert!(ok, "{said}");
    assert_eq!(asked.lines().map(|l| l.split(' ').next().unwrap()).collect::<Vec<_>>(), ["mount", "mkfs.ext4", "mount", "mount"], "a look at STATE, the wipe, both partitions: {asked}");
    assert_eq!(host.copied(), ["update-signing.pub"]);
}

/// git in a stand-in repository, as nobody in particular.
fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@t.example", "-c", "commit.gpgsign=false", "-c", "tag.gpgsign=false", "-c", "init.defaultBranch=master"])
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .expect("git runs");
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// Buildroot's tree carries the hash of every stock package's download, so
/// the tree is held by its commit, on every build: a tag that names another
/// commit, a changed file, a file that is not Buildroot's and a directory
/// that is no checkout each stop the build, and what was built there stays.
/// A clean tree at another release is taken to the pinned one, and what the
/// other release built is removed.
#[test]
fn buildroot_is_the_pinned_commit_and_nothing_else_on_every_build() {
    let host = Host::new("buildroot");
    let lib = repo().join("scripts/lib/buildroot-tree.sh");
    let upstream = host.root.join("upstream");
    let recipe = |text: &str| host.write("upstream/package/foo/foo.mk", text.as_bytes());
    std::fs::create_dir_all(&upstream).unwrap();
    git(&upstream, &["init", "-q"]);
    host.write("upstream/.gitignore", b"/output*\n/dl\n/.config\n");
    recipe("FOO_VERSION = 1\n");
    git(&upstream, &["add", "-A"]);
    git(&upstream, &["commit", "-q", "-m", "one"]);
    git(&upstream, &["tag", "2026.01"]);
    let older = git(&upstream, &["rev-parse", "HEAD"]);
    recipe("FOO_VERSION = 2\n");
    git(&upstream, &["commit", "-q", "-a", "-m", "two"]);
    git(&upstream, &["tag", "-a", "-m", "Release 2026.02", "2026.02"]);
    let pinned = git(&upstream, &["rev-parse", "HEAD"]);
    let url = host.path("upstream");
    let tree = host.root.join("br");
    let take = |commit: &str| host.bash(&["-c", "set -euo pipefail; source \"$1\"; take_buildroot \"$2\" 2026.02 \"$3\" \"$4\"", "--", lib.to_str().unwrap(), tree.to_str().unwrap(), commit, &url]);
    let built = || {
        let (ok, said) = host.bash(&["-c", "set -euo pipefail; source \"$1\"; name_output \"$2\"", "--", lib.to_str().unwrap(), tree.to_str().unwrap()]);
        assert!(ok, "{said}");
        host.write("br/output/images/embraos.img", b"built")
    };
    let still_built = || tree.join("output/images/embraos.img").exists();

    // An empty directory (a container's volume) and none are cloned into.
    std::fs::create_dir_all(&tree).unwrap();
    let (ok, said) = take(&pinned);
    assert!(ok, "{said}");
    assert_eq!(git(&tree, &["rev-parse", "HEAD"]), pinned);
    built();
    // A name that is right is not written again: a write that a full disk cut short would cost the output at the next run.
    let name = std::fs::File::options().write(true).open(tree.join("output/.embraos-buildroot")).unwrap();
    let then = std::time::UNIX_EPOCH + std::time::Duration::from_secs(86_400);
    name.set_modified(then).unwrap();
    built();
    assert_eq!(name.metadata().unwrap().modified().unwrap(), then);
    host.write("br/dl/foo-2.tar.gz", b"download");
    host.write("br/.config", b"BR2=y");
    let (ok, said) = take(&pinned);
    assert!(ok && still_built(), "a tree at the pin is built in as it is, its output, downloads and configuration kept: {said}");

    // A changed recipe, and one that is not Buildroot's.
    let of_the_tree = std::fs::read(tree.join("package/foo/foo.mk")).unwrap();
    host.write("br/package/foo/foo.mk", b"FOO_VERSION = 3\n");
    let (ok, said) = take(&pinned);
    assert!(!ok && said.contains("package/foo/foo.mk") && said.contains("nothing is built") && still_built(), "{said}");
    host.write("br/package/foo/foo.mk", &of_the_tree);
    let stray = host.write("br/package/bar/bar.mk", b"BAR = 1\n");
    let (ok, said) = take(&pinned);
    assert!(!ok && said.contains("package/bar/") && still_built(), "{said}");
    git(&tree, &["config", "status.showUntrackedFiles", "no"]);
    let (ok, said) = take(&pinned);
    assert!(!ok && said.contains("package/bar/"), "whatever the user's git shows of itself: {said}");
    git(&tree, &["config", "--unset", "status.showUntrackedFiles"]);
    std::fs::remove_file(stray).unwrap();

    // The tag names another commit than the pin, in the tree that is there and in a fresh clone.
    let (ok, said) = take(&older);
    assert!(!ok && said.contains(&older) && said.contains(&pinned) && still_built(), "{said}");
    assert_eq!(git(&tree, &["rev-parse", "HEAD"]), pinned, "the tree stays where it was");
    std::fs::remove_dir_all(&tree).unwrap();
    let (ok, said) = take(&older);
    assert!(!ok && said.contains(&older) && said.contains(&pinned), "{said}");

    // Another release, clean and with a change.
    git(&tree, &["checkout", "-q", "2026.01"]);
    built();
    host.write("br/package/foo/foo.mk", b"FOO_VERSION = 3\n");
    let (ok, said) = take(&pinned);
    assert!(!ok && said.contains("package/foo/foo.mk") && still_built(), "{said}");
    assert_eq!(git(&tree, &["rev-parse", "HEAD"]), older);
    git(&tree, &["checkout", "-q", "package/foo/foo.mk"]);
    let (ok, said) = take(&pinned);
    assert!(ok && said.contains("2026.01") && !still_built(), "{said}");
    assert_eq!(git(&tree, &["rev-parse", "HEAD"]), pinned);
    // Cut short while it removed an output, the pin's own too: what is left of it names no release, or still the other one.
    for left in [None, Some(older.as_str())] {
        host.write("br/output/host/bin/gcc", b"half of a toolchain");
        if let Some(commit) = left {
            host.write("br/output/.embraos-buildroot", format!("{commit}\n").as_bytes());
        }
        let (ok, said) = take(&pinned);
        assert!(ok && said.contains("another release's") && !tree.join("output").exists(), "{left:?}: {said}");
    }
    let source = std::fs::read_to_string(&lib).unwrap() + &std::fs::read_to_string(repo().join("scripts/lib/image-common.sh")).unwrap();
    assert!(source.contains("    rm -f \"$1/output/.embraos-buildroot\"\n    rm -rf \"$1/output\"\n"), "the name goes first");
    assert_eq!(source.lines().filter(|line| line.trim_start().starts_with("rm -rf ") && line.contains("/output\"")).count(), 1, "by remove_output alone");
    // A clone that was ended before it had a branch.
    built();
    git(&tree, &["symbolic-ref", "HEAD", "refs/heads/nothing-yet"]);
    git(&tree, &["read-tree", "--empty"]);
    for entry in ["package", ".gitignore"] {
        let entry = tree.join(entry);
        if entry.is_dir() { std::fs::remove_dir_all(entry).unwrap() } else { std::fs::remove_file(entry).unwrap() }
    }
    std::fs::write(tree.join(".git/info/exclude"), "/output\n/dl\n/.config\n").unwrap();
    let (ok, said) = take(&pinned);
    assert!(ok && said.contains("an unfinished clone") && still_built(), "{said}");
    assert_eq!(git(&tree, &["rev-parse", "HEAD"]), pinned);

    // Another release asked for by name alone, for a port: its commit is said.
    let (ok, said) = take("");
    assert!(ok && said.contains(&pinned) && said.contains("no pinned commit"), "{said}");
    std::fs::remove_dir_all(tree.join(".git")).unwrap();
    let (ok, said) = take(&pinned);
    assert!(!ok && said.contains("not a git checkout"), "{said}");

    // The image script takes the tree so, before anything reads it, with a whole commit as its pin.
    let script = std::fs::read_to_string(repo().join("scripts/build-image.sh")).unwrap();
    let at = |needle: &str| script.find(needle).unwrap_or_else(|| panic!("build-image.sh: no `{needle}`"));
    let taken = at("\ntake_buildroot \"$BUILDROOT_DIR\" \"$BUILDROOT_VERSION\" \"$BUILDROOT_COMMIT\"\n");
    // What can refuse the run is asked first, since a tree at another release loses its output there. Where the commit is
    // not known before the tree has the release, the programs are asked about once it has.
    for asked in ["\nrefuse_output_of_another_arch \"$BUILDROOT_DIR\" \"$ARCH\"\n", "\n    [ -z \"$NAMED_COMMIT\" ] || assert_stamp_of_this_buildroot \"target/$RUST_TARGET/release/embraos-release\" \"$NAMED_COMMIT\"\n"] {
        assert!(at(asked) < taken, "{asked}");
    }
    // The output is named once nothing removes it any more, before the first make.
    assert!(taken < at("\nclean_output_of_another_libc ") && at("\nclean_output_of_another_libc ") < at("\nname_output \"$BUILDROOT_DIR\"\n") && at("\nname_output ") < at("make BR2_EXTERNAL="));
    assert!(taken < at("\nif [ \"$BUILDROOT_ONLY\" = true ]; then\n    assert_stamp_of_this_buildroot \"target/$RUST_TARGET/release/embraos-release\" \"$(git -C \"$BUILDROOT_DIR\" rev-parse HEAD)\"\nelse\n    drop_programs_of_another_buildroot \"$RUST_TARGET\"\nfi\n"));
    // A full build that stops among the programs leaves no stamp that would vouch for them.
    assert!(at("\n    rm -f \"target/$RUST_TARGET/release/embraos-release\"\n") < at("\n    cargo build ") && at("\n    cargo build ") < at("\n    write_release_file "));
    assert_eq!(script.matches("git clone").count() + script.matches("git checkout").count(), 0, "by take_buildroot alone");
    let pins = std::fs::read_to_string(&lib).unwrap();
    let pin = pins.lines().find_map(|l| l.strip_prefix("BUILDROOT_PINNED_COMMIT=\"")).and_then(|v| v.strip_suffix('"')).expect("the pin");
    assert!(pin.len() == 40 && pin.bytes().all(|b| b.is_ascii_hexdigit()), "{pin}");
}

/// The release stamp names Buildroot's commit beside this repository's, a
/// run that builds no programs takes the stamp of a build on the same one,
/// and a release is signed from the pinned one alone.
#[test]
fn the_release_stamp_names_the_buildroot_an_image_was_built_with() {
    let host = Host::new("stamp");
    let lib = repo().join("scripts/lib/image-common.sh");
    std::fs::create_dir_all(host.root.join("br")).unwrap();
    git(&host.root, &["init", "-q"]);
    host.write("Cargo.toml", b"[workspace.package]\nversion = \"1.2.3\"\n");
    git(&host.root, &["add", "Cargo.toml"]);
    git(&host.root, &["commit", "-q", "-m", "one"]);
    git(&host.root.join("br"), &["init", "-q"]);
    git(&host.root.join("br"), &["commit", "-q", "--allow-empty", "-m", "buildroot"]);
    let commit = git(&host.root.join("br"), &["rev-parse", "HEAD"]);
    let run = |code: &str| host.bash(&["-c", &format!("set -euo pipefail; source \"$1\"; BUILDROOT_DIR=br; {code}"), "--", lib.to_str().unwrap()]);
    let (ok, said) = run("write_release_file x86_64-unknown-linux-gnu fjall");
    assert!(ok, "{said}");
    let file = host.root.join("target/x86_64-unknown-linux-gnu/release/embraos-release");
    let stamp = std::fs::read_to_string(&file).unwrap();
    assert!(stamp.contains(&format!("\nBUILDROOT={commit}\n")), "{stamp}");
    let same = format!("assert_stamp_of_this_buildroot target/x86_64-unknown-linux-gnu/release/embraos-release {commit}");
    let same = same.as_str();
    assert!(run(same).0);
    // The programs stay while Buildroot does. Those of another one, and those from before a file said whose they are, go.
    let programs = host.root.join("target/x86_64-unknown-linux-gnu");
    let drop = "drop_programs_of_another_buildroot x86_64-unknown-linux-gnu";
    let (ok, said) = run(drop);
    assert!(ok && said.contains("built with another Buildroot") && !file.exists(), "{said}");
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(&file, &stamp).unwrap();
    assert!(run(drop).0 && file.exists(), "linked by this one");
    host.write("target/release/embrad", b"of the host");
    std::fs::write(programs.join(".embraos-buildroot"), format!("{}\n", "0".repeat(40))).unwrap();
    let (ok, said) = run(drop);
    assert!(ok && said.contains("every program is built again") && !file.exists() && host.root.join("target/release/embrad").exists(), "{said}");
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    for other in [stamp.replace(&commit, &"0".repeat(40)), stamp.lines().filter(|l| !l.starts_with("BUILDROOT=")).collect::<Vec<_>>().join("\n")] {
        std::fs::write(&file, other).unwrap();
        let (ok, said) = run(same);
        assert!(!ok && said.contains("--storage-engine"), "{said}");
        // The script of an older commit, which writes no such name, built them over the ones it stands for.
        assert_eq!(std::fs::read_to_string(programs.join(".embraos-buildroot")).unwrap().trim(), commit);
        let (ok, said) = run(drop);
        assert!(ok && said.contains("every program is built again") && !file.exists(), "{said}");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    }
    let release = std::fs::read_to_string(repo().join("scripts/release-update.sh")).unwrap();
    assert!(release.contains("[ \"$IMAGE_BUILDROOT\" = \"$BUILDROOT_PINNED_COMMIT\" ] || {"), "a release's slot image is built with the pinned Buildroot");
}

/// What a release script signs it has read: the slot image and the installer
/// medium, on a stand-in repository at its tag. Without the tool that reads
/// one, and with an image that is not the tagged commit's build, nothing is
/// signed, whatever the flags; `--allow-imported-cas` waives the builder's own
/// certificate authorities and nothing else.
#[test]
fn a_release_is_signed_from_images_that_were_read() {
    let host = Host::new("release");
    let tree = host.root.join("repo");
    for script in ["release-update.sh", "lib/imported-cas.sh", "lib/buildroot-tree.sh"] {
        host.write(&format!("repo/scripts/{script}"), &std::fs::read(repo().join("scripts").join(script)).unwrap());
    }
    host.write("repo/scripts/lib/image-common.sh", b"LINUX_KERNEL_VERSION=\"${LINUX_KERNEL_VERSION:-6.18.67}\"\n");
    host.write("repo/scripts/update-signing.pub", block("PUBLIC KEY").as_bytes());
    host.write("repo/CITATION.cff", b"version: \"1.2.3\"\n");
    host.write("repo/crates/embra-brain/src/migrations/mod.rs", b"pub const CURRENT_SCHEMA_VERSION: u32 = 14;\n");
    host.write("repo/Imported_Intelligence/a.graph.json", b"graph");
    host.write("repo/Seed_Knowledge/b.knowledge.json", b"pack");
    host.write("repo/.gitignore", b"/Imported_CAs/*\n/out/\n");
    git(&tree, &["init", "-q"]);
    git(&tree, &["add", "-A"]);
    git(&tree, &["commit", "-q", "-m", "release"]);
    git(&tree, &["tag", "v1.2.3"]);
    let build = git(&tree, &["rev-parse", "--short=10", "HEAD"]);
    let pins = std::fs::read_to_string(repo().join("scripts/lib/buildroot-tree.sh")).unwrap();
    let buildroot = pins.lines().find_map(|l| l.strip_prefix("BUILDROOT_PINNED_COMMIT=")).unwrap().trim_matches('"').to_string();
    let rootfs = host.write("rootfs.squashfs", b"a slot image");
    let iso = host.write("embraos.iso", b"a medium");
    let key = host.write("release.key", b"a key");
    // The tools: only what this list names is on the PATH.
    std::fs::create_dir_all(host.root.join("only")).unwrap();
    for tool in ["bash", "sh", "sed", "grep", "cut", "tr", "cat", "ls", "head", "awk", "sort", "wc", "mktemp", "mkdir", "rm", "rmdir", "mv", "cp", "date", "stat", "basename", "dirname", "base64", "sha256sum", "git", "env"] {
        let real = ["/usr/bin", "/bin"].iter().map(|d| Path::new(d).join(tool)).find(|p| p.exists()).unwrap_or_else(|| panic!("this host has no {tool}"));
        std::os::unix::fs::symlink(real, host.root.join("only").join(tool)).unwrap();
    }
    // A signature here is the file itself, and every one verifies.
    host.program("openssl", "case \"$1 $2\" in version*) echo 'OpenSSL 3.0.0';; 'pkeyutl -sign') while [ $# -gt 0 ]; do [ \"$1\" != -in ] || cat \"$2\"; shift; done;; esac");
    let stamp = |build: &str, buildroot: &str| host.write("image/etc/embraos-release", format!("VERSION=1.2.3\nBUILD_ID={build}\nARCH=x86_64\nENGINE=fjall\nBUILT=2026-11-05T10:12:00Z\nBUILDROOT={buildroot}\n").as_bytes());
    for file in ["boot/bzImage", "boot/initramfs.cpio.gz", "boot/firmware.cpio.gz", "boot/ucode.cpio", "boot/embraos-slot.cfg"] {
        host.write(&format!("image/{file}"), b"x");
    }
    host.write("image/usr/share/embra/imported-intelligence/a.graph.json", b"graph");
    host.write("image/usr/share/embra/seed-knowledge/b.knowledge.json", b"pack");
    let image = host.path("image");
    let read_slot = format!("case \"$1\" in -cat) cat \"{image}/$3\";; -ls) if [ -d \"{image}/$3\" ]; then for f in \"{image}/$3\"/*; do echo \"squashfs-root/$3/${{f##*/}}\"; done; fi;; esac");
    host.program("unsquashfs", &read_slot);
    let medium = |build: &str| host.write("medium.manifest", format!("VERSION=1.2.3\nBUILD_ID={build}\nARCH=x86_64\nENGINE=fjall\n").as_bytes());
    let read_medium = format!("for last; do :; done; {{ cat '{}'; echo \"ROOTFS_SHA256=$(sha256sum '{rootfs}' | cut -d' ' -f1)\"; }} > \"$last\"", host.path("medium.manifest"));
    host.program("xorriso", &read_medium);
    let run = |more: &[&str]| {
        let _ = std::fs::remove_dir_all(tree.join("out"));
        let script = tree.join("scripts/release-update.sh");
        let mut args = vec!["--tag", "v1.2.3", "--arch", "x86_64", "--engine", "fjall", "--key", &key, "--rootfs", &rootfs, "--iso", &iso, "--out", "out"];
        args.extend(more);
        let out = Command::new("bash").arg(script).args(args).current_dir(&tree).env_clear().env("PATH", format!("{}:{}", host.path("bin"), host.path("only"))).env("TMPDIR", host.path("tmp")).env("GIT_CONFIG_GLOBAL", "/dev/null").output().unwrap();
        let written = std::fs::read_dir(tree.join("out")).map(|d| d.count()).unwrap_or(0);
        (out.status.success(), format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr)), written)
    };
    let refused = |more: &[&str], word: &str| {
        let (ok, said, written) = run(more);
        assert!(!ok && said.contains(word) && written == 0, "{more:?}, {word}: {written} files written: {said}");
    };
    stamp(&build, &buildroot);
    medium(&build);
    let (ok, said, written) = run(&[]);
    assert!(ok && written == 6, "{written}: {said}");
    // `/update` shows the manifest's `built`: the image's time, not the signing's.
    let manifest = std::fs::read_dir(tree.join("out")).unwrap().flatten().map(|f| f.path()).find(|f| f.to_string_lossy().ends_with(".json")).unwrap();
    assert!(std::fs::read_to_string(manifest).unwrap().contains(r#""built":"2026-11-05T10:12:00Z","#));
    host.write("image/etc/embraos-release", format!("VERSION=1.2.3\nBUILD_ID={build}\nARCH=x86_64\nENGINE=fjall\nBUILT=then\nBUILDROOT={buildroot}\n").as_bytes());
    refused(&[], "does not say when it was built");
    stamp(&build, &buildroot);

    // Another build of the slot image, another Buildroot, another build of the medium.
    let own: &[&[&str]] = &[&[], &["--allow-imported-cas"]];
    for flags in own {
        stamp("0123456789", &buildroot);
        refused(flags, "is build '0123456789'");
        stamp(&build, &"0".repeat(40));
        refused(flags, "was built with Buildroot");
        stamp(&build, &buildroot);
        medium("0123456789");
        refused(flags, "is build '0123456789'");
        medium(&build);
        // No tool to read the one or the other with.
        std::fs::remove_file(host.root.join("bin/unsquashfs")).unwrap();
        refused(flags, "there is no unsquashfs");
        host.program("unsquashfs", &read_slot);
        std::fs::remove_file(host.root.join("bin/xorriso")).unwrap();
        refused(flags, "there is no xorriso");
        host.program("xorriso", &read_medium);
        // A graph that is not the commit's.
        let stray = host.write("image/usr/share/embra/imported-intelligence/mine.graph.json", b"mine");
        refused(flags, "mine.graph.json");
        std::fs::remove_file(stray).unwrap();
    }

    // The builder's own authorities, in the image and in the tree.
    let baked = host.write("image/usr/share/embra/ca-certificates/mine.pem", block("CERTIFICATE").as_bytes());
    refused(&[], "carries imported certificate authorities");
    assert!(run(&["--allow-imported-cas"]).0);
    std::fs::remove_file(baked).unwrap();
    std::fs::remove_dir_all(host.root.join("image/usr/share/embra/ca-certificates")).unwrap();
    host.write("repo/Imported_CAs/mine.pem", block("CERTIFICATE").as_bytes());
    refused(&[], "holds certificate files");
    assert!(run(&["--allow-imported-cas"]).0);

    // The image script removes the last build's files before it writes the first of this one.
    let script = std::fs::read_to_string(repo().join("scripts/build-image.sh")).unwrap();
    let step = &script[script.find("\necho \"=== Step 5: Copy outputs ===\"\n").expect("Step 5")..];
    let removed = step.find("\nrm -f output/images/embraos.img output/images/rootfs.squashfs output/images/embraos.iso ").expect("the older files go first");
    assert!(removed < step.find("\ncp ").unwrap());
}

/// What lies on an image's partitions was written by the machine, its
/// workspace by the intelligence: on the host it is no program, no set-uid
/// program and no device, and no other user of the host reaches it while it
/// is mounted, by either script. A restore gives the machine files of root's,
/// whoever the backup belongs to. The checks each script brings pass.
#[test]
fn an_images_partitions_are_mounted_as_data_and_a_restore_is_of_roots_files() {
    let host = Host::new("mounts");
    let mounted_as_data = |asked: &str| {
        let mounts: Vec<&str> = asked.lines().filter(|l| l.starts_with("mount ")).collect();
        assert_eq!(mounts.len(), 2, "STATE and DATA: {asked}");
        for line in mounts {
            let options = line.split(" -o ").nth(1).and_then(|o| o.split(' ').next()).unwrap_or_default();
            for option in ["loop", "nosuid", "nodev", "noexec"] {
                assert!(options.split(',').any(|o| o == option), "{option}: {line}");
            }
            assert!(options.contains("offset=") && options.contains("sizelimit="), "{line}");
            assert!(line.ends_with(" in 700"), "the directory above the mount point is this run's alone: {line}");
        }
    };
    let (ok, said, asked) = host.seed(&[]);
    assert!(ok, "{said}");
    mounted_as_data(&asked);

    // A restore, as root by a stand-in's word, on a backup of another user's.
    host.program("id", "echo 0");
    host.program("rsync", &host.logged("rsync", "\"$@\""));
    for file in ["backups/2026-01-01_000000/state/soul.sha256", "backups/2026-01-01_000000/data/wardsondb/seg"] {
        host.write(file, b"x");
    }
    host.write("backups/2026-01-01_000000/backup.json", b"{}");
    let script = repo().join("scripts/embraos-backup.sh");
    let (disk, backups) = (host.path("disk.img"), host.path("backups"));
    let run = |command: &str| {
        let _ = std::fs::remove_file(host.root.join("asked"));
        let line = format!("export EMBRAOS_BACKUP_DIR='{backups}'; unset SUDO_USER; echo y | bash '{}' --image '{disk}' {command}", script.display());
        let (ok, said) = host.bash(&["-c", &line]);
        assert!(ok, "{command}: {said}");
        std::fs::read_to_string(host.root.join("asked")).unwrap_or_default()
    };
    let asked = run("restore");
    mounted_as_data(&asked);
    let copies: Vec<&str> = asked.lines().filter(|l| l.starts_with("rsync ")).collect();
    assert_eq!(copies.len(), 2, "{asked}");
    assert!(copies.iter().all(|l| l.contains(" --chown=0:0 ")), "{asked}");
    let asked = run("backup");
    mounted_as_data(&asked);
    assert!(!asked.contains("--chown"), "a backup keeps the ids it finds: {asked}");
    mounted_as_data(&run("verify"));

    // Their own checks, which nothing ran but by hand.
    for (script, argument, word) in [("embraos-backup.sh", "self-test", "self-test: PASS"), ("release-update.sh", "--self-test", "self-test: a throwaway key signs")] {
        let out = Command::new("bash").arg(repo().join("scripts").join(script)).arg(argument).env("TMPDIR", host.path("tmp")).env("EMBRAOS_BACKUP_DIR", &backups).env_remove("SUDO_USER").output().unwrap();
        let said = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        assert!(out.status.success() && said.contains(word), "{script} {argument}: {said}");
    }
}

/// `embraos-backup.sh verify` looks and changes nothing. It mounts both
/// partitions read-only, and like a backup and a restore it goes nowhere
/// near an image a VM of this host may have open. A filesystem whose VM was
/// ended and not stopped has its last writes in the journal, which a
/// read-only device cannot replay: it is mounted without the journal then,
/// and that is said.
#[test]
fn a_look_at_an_image_writes_nothing_to_it_and_leaves_a_running_vms_alone() {
    let host = Host::new("a-look-at-an-image");
    host.program("id", "echo 0");
    let script = repo().join("scripts/embraos-backup.sh");
    let (disk, backups) = (host.path("disk.img"), host.path("backups"));
    let run = |command: &str| {
        let _ = std::fs::remove_file(host.root.join("asked"));
        let line = format!("export EMBRAOS_BACKUP_DIR='{backups}'; unset SUDO_USER; bash '{}' --image '{disk}' {command} < /dev/null", script.display());
        let (ok, said) = host.bash(&["-c", &line]);
        (ok, said, std::fs::read_to_string(host.root.join("asked")).unwrap_or_default())
    };
    let options = |asked: &str| -> Vec<Vec<String>> {
        asked.lines().filter_map(|l| l.strip_prefix("mount -o ")).map(|l| l.split(' ').next().unwrap().split(',').map(str::to_string).collect()).collect()
    };
    let has = |mount: &[String], option: &str| mount.iter().any(|o| o == option);

    let (ok, said, asked) = run("verify");
    assert!(ok, "{said}");
    let mounts = options(&asked);
    assert_eq!(mounts.len(), 2, "{asked}");
    assert!(mounts.iter().all(|m| has(m, "ro") && !has(m, "noload")), "both read-only, with their journals: {asked}");
    assert!(!said.contains("journal"), "{said}");
    // A backup reads what the journal holds as well: it mounts as before.
    let (ok, said, asked) = run("backup");
    assert!(ok, "{said}");
    assert!(options(&asked).iter().all(|m| !has(m, "ro")), "{asked}");

    // A mount that the journal stands in the way of.
    host.program("mount", &format!("{}\ncase \"$2\" in *,noload) exit 0 ;; *,ro) echo 'cannot mount read-only' >&2; exit 32 ;; esac", host.logged("mount", "\"$@\"")));
    let (ok, said, asked) = run("verify");
    assert!(ok, "{said}");
    let mounts = options(&asked);
    assert_eq!(mounts.len(), 4, "each once with its journal and once without: {asked}");
    assert!(mounts.iter().all(|m| has(m, "ro")), "never writable: {asked}");
    assert_eq!(said.matches("journal").count(), 2, "said of each of the two: {said}");

    // A VM of this host has the image open, by whatever drive: nothing is mounted, whatever is asked.
    let vm = host.vm(&disk);
    for command in ["verify", "backup", "restore"] {
        let (ok, said, asked) = run(command);
        assert!(!ok && said.contains("is running with this image") && said.contains("/reboot halt"), "{command}: {said}");
        assert_eq!(asked, "", "{command}: nothing is mounted");
    }
    drop(vm);
    // One that runs another image is no matter of this one's.
    let other = host.write("embraos-of-another.img", b"x");
    let _vm = host.vm(&other);
    let (ok, said, asked) = run("verify");
    assert!(ok && asked.starts_with("mount "), "{said}");
}

/// The Mac's wrapper asks the same on its own side, where the VM can be seen
/// (the container that runs the script sees none), for the commands that
/// touch the image.
#[test]
fn the_macs_wrapper_leaves_a_running_vms_image_alone_and_lists_beside_it() {
    let host = Host::new("a-macs-wrapper");
    host.program("docker", &format!("[ \"$1\" = info ] || {}", host.logged("docker", "\"$@\"")));
    let vm = host.vm(&host.path("disk.img"));
    for command in ["backup", "restore", "verify"] {
        let (ok, said, asked) = host.backup("embraos-backup-mac.sh", command);
        assert!(!ok && said.contains("is running with this image"), "{command}: {said}");
        assert_eq!(asked, "", "{command}: no container is started");
    }
    for command in ["list", "self-test"] {
        let (ok, said, asked) = host.backup("embraos-backup-mac.sh", command);
        assert!(ok && asked.starts_with("docker run ") && asked.trim_end().ends_with(command), "{command}: {said}\n{asked}");
    }
    drop(vm);
    let _vm = host.vm(&host.write("another.img", b"x"));
    let (ok, said, asked) = host.backup("embraos-backup-mac.sh", "backup --label pre-rebuild");
    assert!(ok && asked.trim_end().ends_with("backup --label pre-rebuild"), "{said}\n{asked}");
}

/// A backup is whole once it has its record, so the record gets its name
/// last: behind the image's sum, and behind a sync of the files it speaks of.
/// One that is cut before that has none, and a restore passes it over.
#[test]
fn a_backups_record_has_its_name_once_its_files_are_on_the_disk() {
    let host = Host::new("a-backups-record");
    host.program("id", "echo 0");
    // What a backup's directory holds of the record at each of the two moments.
    let held = |what: &str| format!("echo {what} $(cd '{}'/*/ && ls | grep backup.json) >> '{}'", host.path("backups"), host.path("asked"));
    host.program("sha256sum", &format!("{}; echo \"0123  disk\"", held("sum")));
    host.program("sync", &held("sync"));
    let (ok, said, asked) = host.backup("embraos-backup.sh", "backup --label 'pre rebuild_1.2-x'");
    assert!(ok, "{said}");
    let order: Vec<&str> = asked.lines().filter(|l| l.starts_with("sum") || l.starts_with("sync")).collect();
    assert_eq!(order, ["sum", "sync backup.json.part", "sync backup.json"], "{asked}");
    let made = host.backups();
    assert!(made.len() == 1 && made[0].ends_with("_pre rebuild_1.2-x"), "{made:?}");
    let record = std::fs::read_to_string(host.root.join("backups").join(&made[0]).join("backup.json")).unwrap();
    assert!(record.contains("\"label\": \"pre rebuild_1.2-x\"") && record.contains("\"image_sha256\": \"0123\""), "{record}");

    // The end comes while the image is read.
    std::fs::remove_dir_all(host.root.join("backups")).unwrap();
    host.program("sha256sum", "exit 1");
    let (ok, said, _) = host.backup("embraos-backup.sh", "backup");
    assert!(!ok && !said.contains("Backup complete"), "{said}");
    let (_, said, _) = host.backup("embraos-backup.sh", "list");
    assert!(said.contains("not complete: no restore takes it"), "{said}");
    let (ok, said, _) = host.backup("embraos-backup.sh", "restore");
    assert!(!ok && said.contains("No complete backup found"), "{said}");
}

/// A label is part of a directory's name and of a JSON record. One that is
/// neither is refused before anything is mounted: with a slash in it the
/// backup would stand inside another directory, where no restore finds it.
#[test]
fn a_backups_label_is_a_name() {
    let host = Host::new("a-backups-label");
    host.program("id", "echo 0");
    for label in ["pre/rebuild", "../up", "a\"b", "a\\b", "a\nb", "a$(b"] {
        let (ok, said, asked) = host.backup("embraos-backup.sh", &format!("backup --label '{label}'"));
        assert!(!ok && said.contains("A label is letters, digits"), "{label:?}: {said}");
        assert_eq!((asked.as_str(), host.backups()), ("", vec![]), "{label:?}");
    }
    let (ok, said, _) = host.backup("embraos-backup.sh", "backup --label");
    assert!(!ok && said.contains("--label requires a value"), "{said}");
}

/// A restore empties both partitions, so it asks first whether what it is to
/// copy has the room: of a backup that is too large nothing is copied and
/// nothing is removed. What a restore leaves where it is (a model, the OS's
/// own snapshots) takes room on the partition and none of the backup's.
#[test]
fn a_backup_that_does_not_fit_is_restored_over_nothing() {
    let host = Host::new("a-restore-that-does-not-fit");
    host.program("id", "echo 0");
    host.program("rsync", &host.logged("rsync", "\"$@\""));
    host.program("find", &format!("{}; exec /usr/bin/find \"$@\"", host.logged("find", "\"$*\"")));
    host.write("backups/2026-01-01_000000/state/soul.sha256", b"x");
    host.write("backups/2026-01-01_000000/data/wardsondb/seg", &vec![1u8; 3 << 20]);
    host.write("backups/2026-01-01_000000/backup.json", b"{}");
    // KiB and inodes, as `df -Pk` and `df -Pi` have them.
    let has = |kib: u32, inodes: u32| format!("case \"$1\" in -Pi) n={inodes} ;; *) n={kib} ;; esac; printf 'Filesystem 1024-blocks Used Available Capacity Mounted on\\nstand-in %s 10 10 1%% /\\n' $n");
    let blocks = |kib: u32| has(kib, 1000);
    host.program("df", &blocks(2048));
    let (ok, said, asked) = host.backup("embraos-backup.sh", "restore");
    assert!(!ok && said.contains("The backup's DATA does not fit") && said.contains("has 2 MiB for it") && said.contains("Nothing was changed"), "{said}");
    assert!(!asked.contains("rsync") && !asked.contains("rm -rf"), "{asked}");
    // Many small files take their places and hardly a byte: STATE's two here (its directory, the hash).
    host.program("df", &has(4096, 17));
    let (ok, said, asked) = host.backup("embraos-backup.sh", "restore");
    assert!(!ok && said.contains("The backup's STATE does not fit: it has 2 files and directories") && said.contains("has places for 1 ") && said.contains("Nothing was changed"), "{said}");
    assert!(!asked.contains("rsync") && !asked.contains("rm -rf"), "{asked}");
    host.program("df", &blocks(4096));
    let (ok, said, asked) = host.backup("embraos-backup.sh", "restore");
    assert!(ok && said.contains("Restore complete"), "{said}");
    assert_eq!(asked.lines().filter(|l| l.starts_with("rsync ")).count(), 2, "{asked}");

    // The two sums: a name of the machine's own at the root is in neither the backup's nor the room.
    host.write("backups/2026-01-01_000000/data/models/file", &vec![1u8; 2 << 20]);
    host.write("mounted/models/file", &vec![1u8; 1 << 20]);
    host.write("mounted/wardsondb/seg", &vec![1u8; 1 << 20]);
    let script = repo().join("scripts/embraos-backup.sh");
    let sums = format!(
        "set -euo pipefail; eval \"$(sed -n '/^kib_without() {{/,/^}}/p;/^kib_after_clearing() {{/,/^}}/p' '{}')\"; kib_without '{}' models; kib_after_clearing '{}' models backups",
        script.display(),
        host.path("backups/2026-01-01_000000/data"),
        host.path("mounted"),
    );
    let (ok, said) = host.bash(&["-c", &sums]);
    let sums: Vec<u32> = said.lines().map(|l| l.parse().unwrap_or_else(|_| panic!("{said}"))).collect();
    assert!(ok && sums.len() == 2, "{said}");
    assert!((3072..3200).contains(&sums[0]), "the backup without its model: {said}");
    assert!((2900..=3072).contains(&sums[1]), "the partition without its own: {said}");

    // A copy that fails says what the image is then.
    host.program("rsync", "echo 'rsync: write failed' >&2; exit 11");
    let (ok, said, _) = host.backup("embraos-backup.sh", "restore");
    assert!(!ok && said.contains("The restore did not finish") && said.contains("Run the restore again") && !said.contains("Restore complete"), "{said}");
    // So does one that the operator ends.
    host.program("rsync", "kill -TERM $PPID; sleep 0.2");
    let (ok, said, _) = host.backup("embraos-backup.sh", "restore");
    assert!(!ok && said.matches("The restore did not finish").count() == 1 && !said.contains("Restore complete"), "{said}");
    // And one whose partitions are not let go: both are tried, and it is said all the same.
    host.program("mountpoint", "exit 0");
    host.program("umount", &format!("{}\necho 'umount: target is busy' >&2; exit 32", host.logged("umount", "\"$@\"")));
    host.program("rsync", "echo 'rsync: write failed' >&2; exit 11");
    let (ok, said, asked) = host.backup("embraos-backup.sh", "restore");
    assert!(!ok && said.contains("The restore did not finish"), "{said}");
    assert!(asked.lines().filter(|l| l.starts_with("umount ")).count() >= 2 && said.matches("it is still mounted").count() >= 2, "{said} {asked}");
    // Where everything was copied the restore is whole: the mounts alone are left.
    host.program("rsync", "exit 0");
    let (ok, said, _) = host.backup("embraos-backup.sh", "restore");
    assert!(!ok && said.contains("it is still mounted") && !said.contains("did not finish"), "{said}");
}

/// A wipe of STATE alone takes the hash of a sealed soul and leaves the soul
/// on DATA: no boot passes after it. So it is refused with the hash to give
/// back, before anything is written; the mark of a seal that is not finished
/// counts as well, and so does a STATE that cannot be looked at or whose
/// journal holds its last writes. Without a sealed soul it goes on, and so it
/// does where the hash is given or DATA goes too. The last word before a wipe
/// says what stays.
#[test]
fn state_is_not_wiped_away_from_under_a_sealed_soul() {
    let host = Host::new("a-sealed-soul");
    host.state_is_ext4();
    let hash = "0123456789abcdef".repeat(4);
    // STATE as the look finds it: a file of this name, or a partition that does not mount.
    let state_has = |name: &str, text: &str| host.program("mount", &format!("{}\ncase \"$*\" in *,ro*) printf '%s\\n' '{text}' > \"${{@: -1}}/{name}\" ;; esac", host.logged("mount", "\"$@\"")));
    let wiped = |asked: &str| asked.lines().any(|l| l.starts_with("mkfs.ext4"));

    state_has("soul.sha256", &hash);
    let (ok, said, asked) = host.seed(&["--wipe", "state", "--yes"]);
    assert!(!ok && said.contains("this image's soul is sealed") && said.contains(&format!("--wipe state --soul-hash {hash}\n")) && said.contains("--wipe state,data") && said.contains("Nothing was changed"), "{said}");
    assert!(!wiped(&asked) && asked.lines().count() == 1 && asked.contains(",ro "), "looked at, read-only, and no more: {asked}");
    host.empty_tmp();
    // What the refusal says is what goes on.
    let (ok, said, asked) = host.seed(&["--wipe", "state", "--soul-hash", &hash.to_uppercase(), "--yes"]);
    assert!(ok && wiped(&asked), "{said}");
    assert!(host.copied().contains(&"soul.sha256".to_string()), "{:?}", host.copied());
    // With the hash, and no database to hold the soul, no boot passes either.
    assert!(said.contains("WARNING: DATA has no database, and so no soul, and STATE has a soul's hash: the next boot halts") && !said.contains("enters Learning Mode"), "{said}");
    host.empty_tmp();
    // Another one than STATE's halts the next boot as none does, and so does a text that is no hash.
    let (ok, said, asked) = host.seed(&["--wipe", "state", "--soul-hash", &"f0".repeat(32), "--yes"]);
    assert!(!ok && !wiped(&asked) && said.contains(&format!("the hash given is not the one on STATE, {hash}")), "{said}");
    for none in ["0123", &format!("{hash}0"), &"xyz0".repeat(16)] {
        let (ok, said, asked) = host.seed(&["--wipe", "state,data", "--soul-hash", none, "--yes"]);
        assert!(!ok && asked.is_empty() && said.contains("64 hexadecimal digits"), "{none}: {said}");
    }
    host.empty_tmp();
    let (ok, said, asked) = host.seed(&["--wipe", "state,data", "--yes"]);
    assert!(ok && wiped(&asked) && !asked.contains(",ro"), "{said}");
    assert!(!said.contains("DATA stays"), "{said}");
    host.empty_tmp();

    state_has("soul.sealing", &hash);
    let (ok, said, asked) = host.seed(&["--wipe", "state", "--yes"]);
    assert!(!ok && said.contains("is being sealed") && said.contains("Start the machine once") && !wiped(&asked), "{said}");
    host.empty_tmp();
    // A hash that was torn is no hash to give back, and it is a seal's all the same.
    state_has("soul.sha256", "0123");
    let (ok, said, asked) = host.seed(&["--wipe", "state", "--yes"]);
    assert!(!ok && !wiped(&asked) && said.contains("its soul.sha256 holds no hash") && said.contains("--soul-hash <hash>"), "{said}");
    host.empty_tmp();

    state_has("timezone", "UTC");
    let (ok, said, asked) = host.seed(&["--wipe", "state", "--yes"]);
    assert!(ok && wiped(&asked), "{said}");
    assert!(said.contains("DATA stays, and with it the configuration: the provider's key"), "{said}");
    assert!(said.contains("STATE has none") && !said.contains("stays as it is") && said.contains("enters Learning Mode"), "{said}");
    host.empty_tmp();

    // A run that ends behind its wipe says what is missing: the hash that was to be given back above all.
    host.program("mount", &format!("{}\ncase \"$*\" in */data*) echo 'no loop device' >&2; exit 32 ;; esac", host.logged("mount", "\"$@\"")));
    let (ok, said, asked) = host.seed(&["--wipe", "state", "--soul-hash", &hash, "--yes"]);
    assert!(!ok && wiped(&asked) && said.contains("this run did not finish. Wiped already: STATE.") && said.contains("the soul's hash among it") && said.contains("Run the same command again"), "{said}");
    let (ok, said, _) = host.seed(&["--wipe", "state,data", "--yes"]);
    assert!(!ok && said.contains("Wiped already: STATE and DATA.") && !said.contains("the soul's hash among it"), "{said}");
    // A wipe that fails is not one that was made.
    host.program("mkfs.ext4", "echo 'mkfs.ext4: no such device' >&2; exit 1");
    let (ok, said, _) = host.seed(&["--wipe", "state,data", "--yes"]);
    assert!(!ok && said.contains("The wipe of STATE ended in the error above.") && !said.contains("Wiped already"), "{said}");
    host.program("mkfs.ext4", &host.logged("mkfs.ext4", "\"$@\""));
    host.empty_tmp();

    // A STATE that cannot be looked at says nothing of a soul, and its fault can be this host's: the mount's own words, and the ways on.
    host.program("mount", &format!("{}\ncase \"$*\" in *,ro*) echo 'mount: failed to setup loop device' >&2; exit 32 ;; esac", host.logged("mount", "\"$@\"")));
    let (ok, said, asked) = host.seed(&["--wipe", "state", "--yes"]);
    assert!(!ok && !wiped(&asked) && said.contains("(mount: failed to setup loop device") && said.contains("--wipe state,data") && said.contains("--soul-hash <hash>"), "{said}");
    let (ok, said, asked) = host.seed(&["--wipe", "state", "--soul-hash", &hash, "--yes"]);
    assert!(ok && wiped(&asked), "{said}");
    host.empty_tmp();
    // One whose machine was ended and not stopped is looked at without its journal, and the seal can be in there.
    host.program("mount", &format!("{}\ncase \"$*\" in *,ro,noload*) ;; *,ro*) exit 32 ;; esac", host.logged("mount", "\"$@\"")));
    let (ok, said, asked) = host.seed(&["--wipe", "state", "--yes"]);
    assert!(!ok && !wiped(&asked) && said.contains("was ended and not stopped") && said.contains("Start the machine once and stop it"), "{said}");
    host.program("mount", &format!("{}\ncase \"$*\" in *,ro,noload*) echo {hash} > \"${{@: -1}}/soul.sha256\" ;; *,ro*) exit 32 ;; esac", host.logged("mount", "\"$@\"")));
    let (ok, said, _) = host.seed(&["--wipe", "state", "--yes"]);
    assert!(!ok && said.contains(&format!("--wipe state --soul-hash {hash}\n")), "{said}");
    host.empty_tmp();

    // One whose first bytes are not read is no empty one: the disk does not give them, or the image ends before them.
    for unread in ["by the disk", "past the end"] {
        if unread == "by the disk" {
            host.program("dd", "echo 'dd: error reading' >&2; exit 1");
        } else {
            host.without_program("dd");
            host.write("disk.img", &vec![0u8; 64 * 1024]);
        }
        let (ok, said, asked) = host.seed(&["--wipe", "state", "--yes"]);
        assert!(!ok && !wiped(&asked) && said.contains("could not be read from the image"), "{unread}: {said}");
    }
    // A STATE with no filesystem on it is what a wipe is for: it is said, and the operator decides.
    host.write("disk.img", &vec![0u8; 12288 * 512 + 4096]);
    let (ok, said, asked) = host.seed(&["--wipe", "state", "--yes"]);
    assert!(ok && wiped(&asked), "{said}");
    assert!(said.contains("WARNING: STATE holds no filesystem") && said.find("WARNING").unwrap() < said.find("cannot be undone").unwrap(), "{said}");
}

/// What goes into an image is named by the repository: the program that packs
/// the web console's bundle at one version, here and in CI, and the embedding
/// model's two files by their hashes, in the build's stage and in the root
/// filesystem. A download directory from the environment, whose kernel
/// nothing would check, stops the build.
#[test]
fn an_images_inputs_are_the_repositorys() {
    let host = Host::new("inputs-of-an-image");
    let text = |path: &str| std::fs::read_to_string(repo().join(path)).unwrap();
    let value = |text: &str, name: &str| text.lines().find_map(|l| l.trim().strip_prefix(name)).map(|v| v.trim_matches(|c| c == '"' || c == ' ').to_string()).unwrap_or_else(|| panic!("no {name}"));
    let paths = text("scripts/lib/build-paths.sh");
    let pin = value(&paths, "TRUNK_VERSION_PIN=");
    assert_eq!(value(&text(".gitlab-ci.yml"), "TRUNK_VERSION:"), pin, "CI packs the bundle with the same trunk");
    let lib = repo().join("scripts/lib/build-paths.sh");
    let trunk = || host.bash(&["-c", "set -euo pipefail; source \"$1\"; require_trunk; echo goes on", "--", lib.to_str().unwrap()]);
    host.program("trunk", &format!("echo 'trunk {pin}'"));
    assert_eq!(trunk(), (true, "goes on\n".to_string()));
    for other in ["trunk 0.21.1", "trunk 0.21.140", ""] {
        host.program("trunk", &format!("echo '{other}'"));
        let (ok, said) = trunk();
        assert!(!ok && said.contains(&format!("cargo install trunk --locked --version {pin}")), "{other}: {said}");
    }
    for script in ["scripts/build-image.sh", "scripts/lib/mac-container.sh"] {
        let script = text(script);
        assert!(script.find("require_trunk\n").unwrap() < script.find("trunk build --release --locked)").unwrap());
    }

    // The model's two files, each by its hash.
    let common = repo().join("scripts/lib/image-common.sh");
    let model = |dir: &str| host.bash(&["-c", &format!("set -euo pipefail; source \"$1\"; EMBED_ONNX_SHA=$(printf one | sha256sum | cut -d' ' -f1); EMBED_TOKENIZER_SHA=$(printf two | sha256sum | cut -d' ' -f1); embedding_model_is_the_pinned '{dir}' && echo is || echo 'is not'"), "--", common.to_str().unwrap()]).1;
    let dir = host.path("model");
    host.write("model/model.onnx", b"one");
    assert_eq!(model(&dir).trim(), "is not");
    host.write("model/tokenizer.json", b"two");
    assert_eq!(model(&dir).trim(), "is");
    host.write("model/tokenizer.json", b"another");
    assert_eq!(model(&dir).trim(), "is not");
    let build = text("scripts/build-image.sh");
    assert!(build.contains("if embedding_model_is_the_pinned \"$EMBED_STAGE\"; then") && !build.contains("/config.json\" \"$EMBED_BASE"));
    assert!(text("scripts/lib/image-common.sh").contains("embedding_model_is_the_pinned \"$EMBED_TARGET\" || reject_image "));

    // The kernel's tarball is checked where the scripts put it.
    let refused = &build[build.find("if [ -n \"${BR2_DL_DIR:-}\" ]; then").expect("the environment's download directory")..];
    assert!(refused[..refused.find("\nfi\n").unwrap()].contains("exit 1"));
    for sdk in text(".gitlab-ci.yml").split("- key: \"bootlin-").skip(1) {
        assert!(sdk.starts_with("$BOOTLIN_SHA\""), "a kept compiler is the one of the hash: {}", &sdk[..40]);
    }
}

/// A download that is not what the repository names is not built: the
/// kernel's tarball, which Buildroot checks against nothing, and a tarball
/// of the toolchain in the image.
#[test]
fn a_tarball_that_is_not_its_pins_stops_the_build() {
    let host = Host::new("tarballs");
    let common = repo().join("scripts/lib/image-common.sh");
    let run = |code: &str| host.bash(&["-c", &format!("set -euo pipefail; source \"$1\"; LINUX_KERNEL_VERSION=9.9.9; KERNEL_PINS=pins; TOOLCHAIN_PINS=pins; {code}; echo goes on"), "--", common.to_str().unwrap()]);
    host.program("curl", "for last; do :; done; echo 'curl was asked' >&2; exit 22");
    let sum = |text: &str| {
        let file = host.write("sum", text.as_bytes());
        host.bash(&["-c", &format!("sha256sum '{file}' | cut -d' ' -f1")]).1.trim().to_string()
    };
    host.write("pins", format!("{}  linux-9.9.9.tar.xz\n{}  rustc-1.0.tar.xz\n", sum("the kernel"), sum("the compiler")).as_bytes());
    let kernel = host.write("br/dl/linux/linux-9.9.9.tar.xz", b"the kernel");
    assert_eq!(run("stage_kernel_tarball br >/dev/null"), (true, "goes on\n".to_string()));
    host.write("br/dl/linux/linux-9.9.9.tar.xz", b"another kernel");
    let (ok, said) = run("stage_kernel_tarball br");
    assert!(!ok && said.contains("does not match its pin"), "{said}");
    assert!(!Path::new(&kernel).exists(), "and it is not left for the next build to find");
    let (ok, said) = run("stage_kernel_tarball br");
    assert!(!ok && said.contains("curl was asked") && said.contains("download of linux-9.9.9.tar.xz failed"), "{said}");
    host.write("rustc-1.0.tar.xz", b"the compiler");
    assert!(run("verify_toolchain_tarball rustc-1.0 .").0);
    host.write("rustc-1.0.tar.xz", b"another compiler");
    let (ok, said) = run("verify_toolchain_tarball rustc-1.0 .");
    assert!(!ok && said.contains("does not match its pin"), "{said}");
    let (ok, said) = run("verify_toolchain_tarball rustc-2.0 .");
    assert!(!ok && said.contains("no pinned sha256"), "{said}");
}

/// The files of a root filesystem that run as their owner are the three
/// known ones, and a fourth stops the build with its name.
#[test]
fn an_image_with_another_set_uid_file_is_refused() {
    let host = Host::new("setuid");
    let common = repo().join("scripts/lib/image-common.sh");
    let known = "-rwsr-xr-x 0/0 764504 2026-12-28 12:01 squashfs-root/bin/busybox\n-rwxr-xr-x 0/0 1 2026-12-28 12:01 squashfs-root/usr/bin/git\n-rwsr-x--- 0/101 63544 2026-12-28 12:01 squashfs-root/usr/libexec/dbus-daemon-launch-helper\n-rws--x--x 0/0 506120 2026-12-28 12:01 squashfs-root/usr/libexec/ssh-keysign\ndrwxrwxrwt 0/0 3 2026-12-20 09:37 squashfs-root/tmp\n";
    let refused_for = |listing: &str| {
        host.write("listing", listing.as_bytes());
        host.program("unsquashfs", &format!("cat '{}'", host.path("listing")));
        host.bash(&["-c", "set -euo pipefail; source \"$1\"; BUILDROOT_DIR=br; assert_set_uid_files unsquashfs rootfs.squashfs; echo goes on", "--", common.to_str().unwrap()])
    };
    let (ok, said) = refused_for(known);
    assert!(ok && said.contains("goes on"), "{said}");
    for more in ["-rwsr-xr-x 0/0 9 2026-12-28 12:01 squashfs-root/usr/bin/new one\n", "-rwxr-sr-x 0/5 9 2026-12-28 12:01 squashfs-root/usr/bin/new one\n"] {
        let (ok, said) = refused_for(&format!("{known}{more}"));
        assert!(!ok && said.contains("/usr/bin/new one"), "{said}");
    }
    let (ok, said) = refused_for("");
    assert!(!ok, "a listing that could not be read says nothing: {said}");
}

/// A copy that fails ends the run with its name, and a key an earlier run
/// left in STATE's folder is named.
#[test]
fn a_copy_that_fails_ends_the_run_and_a_key_that_is_there_is_named() {
    let host = Host::new("copy");
    host.write("cas/good.pem", block("CERTIFICATE").as_bytes());
    let folder = host.path("cas");
    host.program("cp", "echo 'cp: No space left on device' >&2; exit 1");
    let (ok, said, _) = host.seed(&["--ca-dir", &folder]);
    assert!(!ok && said.contains("good.pem") && said.contains("could not be copied"), "{said}");
    assert!(!said.contains("Done:") && !said.contains("Seed complete"), "{said}");
    std::fs::remove_file(host.root.join("bin/cp")).unwrap();
    host.empty_tmp();
    // The mount brings what an earlier run copied.
    let earlier = host.write("earlier-key.pem", block(&format!("{} KEY", "PRIVATE")).as_bytes());
    host.program("mount", &format!("mkdir -p \"${{@: -1}}/ca-certificates\"; cp '{earlier}' \"${{@: -1}}/ca-certificates/\""));
    let (ok, said, _) = host.seed(&["--ca-dir", &folder]);
    assert!(ok, "{said}");
    assert!(said.contains("WARNING") && said.contains("earlier-key.pem") && said.contains("/ca remove"), "{said}");
}

/// embraOS-QNM (experimental) on an image that is seeded: what the QNM
/// service learned is on DATA, so a wipe of DATA takes it with the soul it
/// was learned under, and the wipe's list says so. The operator's switches
/// are on STATE: a wipe of DATA alone leaves them, as it leaves every other
/// setting there, and a seeding makes no directory for the service (embrad
/// makes the service's own).
#[test]
fn a_wipe_of_data_names_what_the_qnm_service_learned_and_leaves_its_switches_on_state() {
    let host = Host::new("qnm-seed");
    host.program(
        "mount",
        "case \"$*\" in *offset=6291456,*) \
            mkdir -p \"${@: -1}/qnm\"; \
            printf 'deadbeef\\n' > \"${@: -1}/soul.sha256\"; \
            printf 'qnm=on\\ngate=on\\n' > \"${@: -1}/qnm/settings\"; \
         ;; esac",
    );
    let (ok, said, _) = host.seed(&["--wipe", "data", "--yes"]);
    assert!(ok, "{said}");
    let data_line = said.lines().find(|line| line.trim_start().starts_with("DATA ")).unwrap_or_else(|| panic!("the wipe's list names DATA: {said}"));
    assert!(data_line.contains("what the QNM service learned"), "{data_line}");
    assert!(said.contains("Removed STATE/soul.sha256"), "{said}");
    assert!(!said.contains("STATE/qnm"), "nothing is said of the switches, which stay: {said}");
    assert_eq!(host.copied(), ["qnm/settings"], "the hash went with the soul, and the operator's switches are as they were");

    // The seeding made nothing for the service on STATE beside what was there.
    let mut looked = 0;
    for entry in std::fs::read_dir(host.root.join("tmp")).unwrap().flatten() {
        let state_qnm = entry.path().join("state/qnm");
        if state_qnm.exists() {
            looked += 1;
            let names: Vec<String> = std::fs::read_dir(&state_qnm).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
            assert_eq!(names, ["settings"]);
            assert_eq!(std::fs::read_to_string(state_qnm.join("settings")).unwrap(), "qnm=on\ngate=on\n");
        }
    }
    assert_eq!(looked, 1, "one STATE was mounted");
}
