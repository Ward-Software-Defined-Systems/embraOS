//! The host's scripts that seed a disk image, run on stand-in directories
//! with stand-in programs in front of the PATH: what a stand-in is asked to
//! do goes into a log, and nothing of this machine is touched.
#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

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
        host.program("mount", &host.logged("mount", "\"${@: -1}\""));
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
                if entry.path().is_dir() { walk(&entry.path(), under, found) } else { found.push(entry.path().strip_prefix(under).unwrap().to_str().unwrap().split_once('/').unwrap().1.to_string()) }
            }
        }
        let mut found = Vec::new();
        walk(&self.root.join("tmp"), &self.root.join("tmp"), &mut found);
        found.sort();
        found
    }

    fn empty_tmp(&self) {
        let _ = std::fs::remove_dir_all(self.root.join("tmp"));
        std::fs::create_dir_all(self.root.join("tmp")).unwrap();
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
    host.write("phase0/wardsondb/segment", &vec![1u8; 400 * 1024]);
    host.program("df", "printf 'Filesystem 1024-blocks Used Available Capacity Mounted on\\nstand-in 1000 990 10 99%% /\\n'");
    let (ok, said, asked) = host.seed(&["--wipe", "state", "--yes", "--phase0-data", &host.path("phase0")]);
    assert!(!ok && said.contains("does not fit on DATA") && said.contains("what --wipe names (state) is wiped already") && asked.starts_with("mkfs.ext4"), "{said}\n{asked}");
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
    let (ok, said, asked) = host.seed(&["--wipe", "state", "--yes", "--update-key", &public]);
    assert!(ok, "{said}");
    assert_eq!(asked.lines().map(|l| l.split(' ').next().unwrap()).collect::<Vec<_>>(), ["mkfs.ext4", "mount", "mount"], "{asked}");
    assert_eq!(host.copied(), ["update-signing.pub"]);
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
