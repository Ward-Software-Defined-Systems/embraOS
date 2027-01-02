//! The release stamp a slot carries, `/etc/embraos-release`, written by the
//! image build (`scripts/lib/image-common.sh::write_release_file`): the
//! workspace version, the commit, the architecture, the storage engine baked
//! into embrad, and when it was built.

use std::fmt;
use std::io;
use std::path::Path;

pub const PATH: &str = "/etc/embraos-release";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Release {
    pub version: String,
    pub build_id: String,
    pub arch: String,
    pub engine: String,
    pub built: String,
}

#[derive(Debug)]
pub enum ReleaseError {
    MissingKey(&'static str),
    Io(io::Error),
}

impl fmt::Display for ReleaseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ReleaseError::MissingKey(k) => write!(f, "the release file lacks {k}"),
            ReleaseError::Io(e) => write!(f, "the release file could not be read: {e}"),
        }
    }
}

impl std::error::Error for ReleaseError {}

impl From<io::Error> for ReleaseError {
    fn from(e: io::Error) -> Self {
        ReleaseError::Io(e)
    }
}

impl Release {
    /// `KEY=VALUE` lines; blank lines and `#` comments are skipped; a value
    /// may be quoted. The five keys are required.
    pub fn parse(text: &str) -> Result<Release, ReleaseError> {
        let get = |key: &'static str| -> Result<String, ReleaseError> {
            text.lines()
                .map(str::trim)
                .filter(|l| !l.is_empty() && !l.starts_with('#'))
                .filter_map(|l| l.split_once('='))
                .filter(|(k, _)| k.trim() == key)
                .map(|(_, v)| v.trim().trim_matches('"').to_string())
                .rfind(|v| !v.is_empty())
                .ok_or(ReleaseError::MissingKey(key))
        };
        Ok(Release {
            version: get("VERSION")?,
            build_id: get("BUILD_ID")?,
            arch: get("ARCH")?,
            engine: get("ENGINE")?,
            built: get("BUILT")?,
        })
    }

    pub fn read() -> Result<Release, ReleaseError> {
        Release::read_from(Path::new(PATH))
    }

    pub fn read_from(path: &Path) -> Result<Release, ReleaseError> {
        Release::parse(&std::fs::read_to_string(path)?)
    }

    /// The build the swarm compares (`embra_swarm::builds`: an epoch's
    /// machines all run one build): the version and the commit, and when
    /// the image was built where no commit names it whole (a build with
    /// changes that were not committed, `-dirty`, or one made where git did
    /// not answer, `unknown`): two images of such a build are one build
    /// only when they are one image. The architecture and the storage
    /// engine are no part of it, since an epoch's machines may differ in
    /// both.
    pub fn swarm_build(&self) -> String {
        let named_whole = !self.build_id.ends_with("-dirty") && self.build_id != "unknown";
        if named_whole { format!("{} {}", self.version, self.build_id) } else { format!("{} {} {}", self.version, self.build_id, self.built) }
    }

    /// When the image was built, in seconds after the epoch: the earliest
    /// the clock can truthfully read while this release runs (embrad's
    /// floor, `clock.rs`). `None` when `BUILT` is not an RFC 3339 time.
    pub fn built_unix(&self) -> Option<i64> {
        crate::clock::parse_rfc3339(&self.built)
    }
}

impl fmt::Display for Release {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} ({}, {}, {}, built {})", self.version, self.build_id, self.arch, self.engine, self.built)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_release_file_parses_its_five_keys_and_a_missing_one_is_an_error() {
        let text = "VERSION=0.24.0-phase2\nBUILD_ID=2cb4d14abc-dirty\nARCH=x86_64\nENGINE=\"fjall\"\n# when\nBUILT=2026-11-05T10:12:00Z\n";
        let r = Release::parse(text).unwrap();
        assert_eq!(r.version, "0.24.0-phase2");
        assert_eq!(r.build_id, "2cb4d14abc-dirty");
        assert_eq!(r.arch, "x86_64");
        assert_eq!(r.engine, "fjall");
        assert_eq!(r.built, "2026-11-05T10:12:00Z");
        assert_eq!(r.built_unix(), Some(1_793_873_520));
        assert_eq!(r.to_string(), "0.24.0-phase2 (2cb4d14abc-dirty, x86_64, fjall, built 2026-11-05T10:12:00Z)");
        let err = Release::parse("VERSION=1\nBUILD_ID=x\nARCH=aarch64\nBUILT=now\n").unwrap_err();
        assert!(matches!(err, ReleaseError::MissingKey("ENGINE")));
        let undated = Release::parse("VERSION=1\nBUILD_ID=x\nARCH=aarch64\nENGINE=fjall\nBUILT=now\n").unwrap();
        assert_eq!(undated.built_unix(), None, "a stamp that is no time gives no floor");
        assert!(err.to_string().contains("ENGINE"));
        assert!(matches!(Release::read_from(Path::new("/nonexistent/embraos-release")), Err(ReleaseError::Io(_))));
    }

    /// The swarm's build is the version and the commit; an image no commit
    /// names whole is that image alone, by when it was built. Neither the
    /// architecture nor the storage engine is part of it.
    #[test]
    fn the_swarms_build_is_the_version_and_the_commit_and_the_time_where_no_commit_names_the_image() {
        let stamp = |build_id: &str, arch: &str, engine: &str| Release::parse(&format!("VERSION=0.36.0-phase2\nBUILD_ID={build_id}\nARCH={arch}\nENGINE={engine}\nBUILT=2026-12-21T15:40:00Z\n")).unwrap();
        assert_eq!(stamp("0a1b2c3d4e", "x86_64", "fjall").swarm_build(), "0.36.0-phase2 0a1b2c3d4e");
        assert_eq!(stamp("0a1b2c3d4e", "aarch64", "rocksdb").swarm_build(), "0.36.0-phase2 0a1b2c3d4e", "another architecture and engine, one build");
        assert_eq!(stamp("0a1b2c3d4e-dirty", "x86_64", "fjall").swarm_build(), "0.36.0-phase2 0a1b2c3d4e-dirty 2026-12-21T15:40:00Z");
        assert_eq!(stamp("unknown", "x86_64", "fjall").swarm_build(), "0.36.0-phase2 unknown 2026-12-21T15:40:00Z");
    }

    /// What a build leaves of its host in what it produces
    /// (`scripts/lib/build-paths.sh`), run on stand-in directories. rustc is
    /// handed a stand-in for every directory of the build host, the home
    /// first (it applies the last prefix that matches); the read-back stops
    /// on a program that names the builder's home and passes one that names
    /// a neighbour's; a root filesystem loses the records of its build and
    /// nothing else. The image script hands the stand-ins over before the
    /// first cargo runs and reads the programs back after the last. The two
    /// packages Buildroot compiles that name their sources are handed a
    /// stand-in for its directory, a third is patched, and one built before
    /// that is found and cleaned. The kernel's banner names the image.
    #[cfg(unix)]
    #[test]
    fn a_build_hands_rustc_a_stand_in_for_each_of_its_hosts_directories_and_reads_the_result_back() {
        use std::os::unix::fs::PermissionsExt;
        use std::process::Command;
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let script = repo.join("scripts/lib/build-paths.sh");
        let root = std::env::temp_dir().join(format!("embra-build-paths-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        // As the kernel names it: a directory reached through a link is
        // listed under both names, and a temporary directory can be one.
        let root = root.canonicalize().unwrap();
        let (home, checkout) = (root.join("home/ann"), root.join("home/ann/projects/embraOS"));
        std::fs::create_dir_all(&checkout).unwrap();
        let text = |p: &Path| p.to_str().unwrap().to_string();
        let run = |env: &[(&str, &str)], args: &[&str]| {
            let out = Command::new("bash").arg(&script).args(args).current_dir(&root).env_clear().env("PATH", std::env::var_os("PATH").unwrap_or_default()).envs(env.iter().copied()).output().expect("bash runs the script");
            (out.status.code(), String::from_utf8_lossy(&out.stdout).into_owned(), String::from_utf8_lossy(&out.stderr).into_owned())
        };
        let (h, c) = (text(&home), text(&checkout));

        // The stand-ins, behind the builder's own flags, the home first.
        let (code, flags, _) = run(&[("HOME", &h), ("RUSTFLAGS", "-D warnings")], &["export_builder_path_remaps", &c]);
        assert_eq!(code, Some(0));
        assert_eq!(
            flags,
            format!("-D\nwarnings\n--remap-path-prefix={h}=/builder\n--remap-path-prefix={c}=/embraOS\n--remap-path-prefix={h}/.cargo=/cargo\n--remap-path-prefix={h}/.rustup=/rustup\n")
        );
        // What the read-back looks for: the home alone here; in a container
        // neither /root nor /work, which name nobody.
        assert_eq!(run(&[("HOME", &h)], &["builder_needles", &c]).1, format!("{h}/\n"));
        assert_eq!(run(&[("HOME", "/root")], &["builder_needles", "/work"]).1, "/root/.cargo/\n/root/.rustup/\n");

        // The read-back: two programs and a bundle that carry the stand-ins.
        let (release, bundle) = (root.join("release"), root.join("bundle"));
        std::fs::create_dir_all(release.join("deps")).unwrap();
        std::fs::create_dir_all(&bundle).unwrap();
        let program = |name: &str, body: &str| {
            let file = release.join(name);
            std::fs::write(&file, format!("\u{7f}ELF\0{body}\0")).unwrap();
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        program("embrad", "/cargo/registry/src/tonic-0.14.9/src/codec/decode.rs");
        // a neighbour whose login begins with the builder's
        program("embra-web", &format!("{h}a/.cargo/registry/src/x-1.0/src/lib.rs"));
        // cargo's own records beside the programs name the directories and are not programs
        std::fs::write(release.join("embrad.d"), format!("{h}/.cargo/registry/src/x-1.0/src/lib.rs\n")).unwrap();
        std::fs::write(release.join("deps/libx.rlib"), format!("{h}/.cargo/registry/src/x-1.0/src/lib.rs\n")).unwrap();
        std::fs::write(bundle.join("app.wasm"), "\0asm\0/embraOS/crates/embra-tools-core/src/mask.rs\0").unwrap();
        let read_back = || run(&[("HOME", &h)], &["assert_programs_name_no_builder_dir", &c, "release", "bundle"]);
        let (code, said, _) = read_back();
        assert_eq!((code, said.as_str()), (Some(0), "build paths: none of this host's directories in the 2 programs under release or in the web bundle\n"));
        // A program built without them stops the build and is named with its text.
        program("embra-brain", &format!("{h}/.cargo/registry/src/tonic-0.14.9/src/codec/decode.rs:290"));
        let (code, _, refusal) = read_back();
        assert_eq!(code, Some(1));
        assert!(refusal.contains(&format!("       release/embra-brain\n         {h}/.cargo/registry/src/tonic-0.14.9/src/codec/decode.rs:290\n")), "{refusal}");
        assert!(!refusal.contains("release/embra-web") && !refusal.contains("release/embrad"), "{refusal}");
        std::fs::remove_file(release.join("embra-brain")).unwrap();
        // So does a bundle that names the checkout.
        std::fs::write(bundle.join("app.wasm"), format!("\0asm\0{c}/crates/embra-tools-core/src/mask.rs\0")).unwrap();
        let (code, _, refusal) = read_back();
        assert_eq!(code, Some(1));
        assert!(refusal.contains("       bundle/app.wasm\n"), "{refusal}");

        // The records of a build go from a root filesystem, and nothing else.
        let rootfs = root.join("rootfs");
        let kept = ["opt/rust/RUST_VERSION", "opt/rust/lib/rustlib/components", "usr/bin/sqlite3", "usr/lib/libicuuc.so.78.2", "usr/lib/libicuio.so.78.2", "usr/lib/libstdc++.so.6.0.33", "usr/lib/libxslt.so.1.1.43"];
        let records = [
            "opt/rust/lib/rustlib/install.log",
            "opt/rust/lib/rustlib/uninstall.sh",
            "opt/rust/lib/rustlib/manifest-rustc",
            "opt/rust/lib/rustlib/manifest-rust-std-wasm32-unknown-unknown",
            "usr/lib/icu/78.2/Makefile.inc",
            "usr/lib/icu/78.2/pkgdata.inc",
            "usr/bin/icuexportdata",
            "usr/bin/pkgdata",
            "usr/lib/libicutu.so.78.2",
            "usr/lib/libicutest.so.78.2",
            "usr/lib/xsltConf.sh",
            "usr/lib/libstdc++.so.6.0.33-gdb.py",
        ];
        for file in kept.iter().chain(&records) {
            let file = rootfs.join(file);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, "x").unwrap();
        }
        assert_eq!(run(&[], &["remove_build_records", "rootfs"]).0, Some(0));
        for file in kept {
            assert!(rootfs.join(file).exists(), "{file} stays");
        }
        for file in records {
            assert!(!rootfs.join(file).exists(), "{file} goes");
        }
        assert!(!rootfs.join("usr/lib/icu").exists());
        assert_eq!(run(&[], &["remove_build_records", "rootfs"]).0, Some(0), "a second run over a clean tree succeeds");

        // A package Buildroot compiled before the compiler was handed a
        // stand-in for its directory is found in the target directory the
        // last build left, once however many names its file has; one that
        // carries the stand-in is not.
        std::fs::write(rootfs.join("usr/bin/sqlite3"), "\u{7f}ELF\0/buildroot/build/sqlite-3.51.3/shell.c\0").unwrap();
        std::fs::write(rootfs.join("usr/lib/libWPEWebKit-2.0.so.1.6.10"), format!("\u{7f}ELF\0{c}/buildroot-src/output/build/wpewebkit-2.50.5/Source/x.cpp\0")).unwrap();
        std::os::unix::fs::symlink("libWPEWebKit-2.0.so.1.6.10", rootfs.join("usr/lib/libWPEWebKit-2.0.so.1")).unwrap();
        assert_eq!(run(&[("HOME", &h)], &["packages_naming_builder_dirs", &c, "rootfs"]), (Some(0), "wpewebkit\n".to_string(), String::new()));

        // With a strip program a file is judged as the image carries it. A
        // build that stopped inside make leaves the target directory's files
        // unstripped, and what such a file names of the toolchain's own
        // build (libgcc's line tables, on aarch64) is in the part strip takes
        // away: its package was built with the stand-in and is not named.
        // The stand-in takes Buildroot's own arguments and writes the file
        // up to its marker.
        let strip = root.join("strip");
        std::fs::write(&strip, "#!/bin/sh\n[ \"$1 $2 $3\" = \"--remove-section=.comment --remove-section=.note -o\" ] && [ $# = 5 ] || exit 2\nsed '/^SYMBOLS$/,$d' \"$5\" > \"$4\"\n").unwrap();
        std::fs::set_permissions(&strip, std::fs::Permissions::from_mode(0o755)).unwrap();
        let strip_path = strip.to_str().unwrap().to_string();
        let webkit = rootfs.join("usr/lib/libWPEWebKit-2.0.so.1.6.10");
        let named = |with: Option<&str>| {
            let mut args = vec!["packages_naming_builder_dirs", c.as_str(), "rootfs"];
            args.extend(with);
            run(&[("HOME", &h)], &args)
        };
        std::fs::write(&webkit, format!("\u{7f}ELF\0/buildroot/build/wpewebkit-2.50.5/Source/x.cpp\0\nSYMBOLS\n{c}/buildroot-src/output/build/host-gcc-final-14.3.0/build/aarch64-buildroot-linux-gnu/libgcc\0\n")).unwrap();
        assert_eq!(named(None), (Some(0), "wpewebkit\n".to_string(), String::new()), "read as it lies, the unstripped file names the toolchain's build");
        assert_eq!(named(Some(&strip_path)), (Some(0), String::new(), String::new()), "stripped, it names nothing: no package to build again");
        // A file that names the builder in what the image carries is named, stripped or not.
        std::fs::write(&webkit, format!("\u{7f}ELF\0{c}/buildroot-src/output/build/wpewebkit-2.50.5/Source/x.cpp\0\nSYMBOLS\nx\n")).unwrap();
        assert_eq!(named(Some(&strip_path)), (Some(0), "wpewebkit\n".to_string(), String::new()));
        // A file the program does not take is judged as it is, and nothing is left behind in the temporary directory.
        let failing = root.join("strip-fails");
        std::fs::write(&failing, "#!/bin/sh\nexit 1\n").unwrap();
        std::fs::set_permissions(&failing, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(&webkit, format!("\u{7f}ELF\0x\0\nSYMBOLS\n{c}/buildroot-src/output/build/host-gcc-final-14.3.0/libgcc\0\n")).unwrap();
        let tmp = root.join("tmp");
        std::fs::create_dir_all(&tmp).unwrap();
        let tmp_path = tmp.to_str().unwrap().to_string();
        assert_eq!(run(&[("HOME", &h), ("TMPDIR", &tmp_path)], &["packages_naming_builder_dirs", &c, "rootfs", failing.to_str().unwrap()]), (Some(0), "wpewebkit\n".to_string(), String::new()));
        assert_eq!(run(&[("HOME", &h), ("TMPDIR", &tmp_path)], &["packages_naming_builder_dirs", &c, "rootfs", &strip_path]), (Some(0), String::new(), String::new()));
        assert_eq!(std::fs::read_dir(&tmp).unwrap().count(), 0, "the stripped copies are removed");
        std::fs::write(&webkit, format!("\u{7f}ELF\0{c}/buildroot-src/output/build/wpewebkit-2.50.5/Source/x.cpp\0")).unwrap();

        // Who a built kernel's banner names, from the header its build wrote.
        let header = root.join("linux/include/generated/compile.h");
        std::fs::create_dir_all(header.parent().unwrap()).unwrap();
        std::fs::write(&header, "#define UTS_MACHINE\t\t\"x86_64\"\n#define LINUX_COMPILE_BY\t\"ann\"\n#define LINUX_COMPILE_HOST\t\"buildhost\"\n").unwrap();
        assert_eq!(run(&[], &["kernel_banner_builder", "linux"]), (Some(0), "ann@buildhost\n".to_string(), String::new()));
        assert_eq!(run(&[], &["kernel_banner_builder", "no-kernel"]), (Some(0), String::new(), String::new()), "a kernel not built yet names nobody");
        let _ = std::fs::remove_dir_all(&root);

        // The image script hands the stand-ins over before the first cargo
        // runs (trunk's) and reads the programs back after the cross-build,
        // and post_build.sh removes the records.
        {
            let name = "scripts/build-image.sh";
            let text = std::fs::read_to_string(repo.join(name)).unwrap();
            let at = |needle: &str| text.find(needle).unwrap_or_else(|| panic!("{name}: no `{needle}`"));
            let (remaps, trunk, cargo, read) = (at("\n    export_builder_path_remaps "), at("trunk build --release --locked)"), at("\n    cargo build --release --locked --target "), at("\n    assert_programs_name_no_builder_dir "));
            assert!(remaps < trunk && trunk < cargo && cargo < read, "{name}: the stand-ins, trunk, the cross-build, the read-back, in that order");
            assert_eq!(text.matches("\n    cargo build ").count(), 1, "{name}: one cross-build, the one that is read back");
            // The target directory of the last build is read for such a
            // package before it is removed.
            assert!(at("\nclean_packages_that_name_the_builder \"$BUILDROOT_DIR\"\n") < at("\n    rm -rf output/target && \\\n"), "{name}: the last build's target directory is read before it goes");
            // A kernel that names its builder is made to link again before make runs.
            assert!(at("\nrelink_kernel_that_names_its_builder \"$BUILDROOT_DIR\"\n") < at("\n    make BR2_EXTERNAL="), "{name}: the kernel's banner is looked at before make");
        }
        // The compiler's stand-in for Buildroot's own directory, for the two
        // packages that name their sources, and libpsl's table without a name.
        let external = std::fs::read_to_string(repo.join("buildroot/external.mk")).unwrap();
        for line in ["\nEMBRAOS_BUILD_DIR_MAP = -ffile-prefix-map=$(BASE_DIR)=/buildroot\n", "\nSQLITE_CFLAGS += $(EMBRAOS_BUILD_DIR_MAP)\n", "-DCMAKE_C_FLAGS=\"$(TARGET_CFLAGS) $(EMBRAOS_BUILD_DIR_MAP)\"", "-DCMAKE_CXX_FLAGS=\"$(TARGET_CXXFLAGS) $(EMBRAOS_BUILD_DIR_MAP)\""] {
            assert!(external.contains(line), "external.mk: {line}");
        }
        // The kernel's build is handed the one name the read-back looks for.
        let library = std::fs::read_to_string(&script).unwrap();
        let built_by = library.lines().find_map(|l| l.strip_prefix("KERNEL_BUILT_BY=\"")).and_then(|v| v.strip_suffix('"')).expect("KERNEL_BUILT_BY in the library");
        assert!(external.contains(&format!("\nLINUX_MAKE_ENV += KBUILD_BUILD_USER={built_by} KBUILD_BUILD_HOST={built_by}\n")), "external.mk hands the kernel's build {built_by} for both names");
        let patch = std::fs::read_to_string(repo.join("buildroot/patches/libpsl/0001-the-built-in-table-names-no-file.patch")).unwrap();
        assert!(patch.contains("\n+  text += b'static const char _psl_filename[] = \"\";\\n'\n"), "libpsl's table names no file");
        let post_build = std::fs::read_to_string(repo.join("buildroot/board/embraos/post_build.sh")).unwrap();
        assert!(post_build.contains("\nremove_build_records \"${TARGET_DIR}\"\n"));
    }

    /// `scripts/lib/elf_check.py`, which the image checks run on the root
    /// filesystem (`assert_rootfs_programs_load`) and on embra-init
    /// (`assert_init_is_static`), on stand-in trees made of this host's own
    /// glibc files: a program with its loader and its library passes, and
    /// each rule is broken once (a missing library, a missing interpreter,
    /// another loader than busybox's, a version the library does not
    /// define, another machine, a link that leads out of the tree). Firmware
    /// is passed over; a static program passes the static check and a
    /// dynamic one does not.
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    #[test]
    fn every_program_of_a_root_filesystem_finds_its_loader_its_libraries_and_their_versions() {
        use std::os::unix::fs::symlink;
        use std::path::PathBuf;
        use std::process::{Command, Output};
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let checker = repo.join("scripts/lib/elf_check.py");
        let root = std::env::temp_dir().join(format!("embra-elf-check-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        // This host's glibc: /bin/true, its loader and libc.so.6, and a
        // library that defines no GLIBC_ version (libgcc_s).
        let host = |name: &str| -> PathBuf {
            ["/lib/x86_64-linux-gnu", "/usr/lib/x86_64-linux-gnu", "/lib64", "/usr/lib64"]
                .iter()
                .map(|d| Path::new(d).join(name))
                .find(|p| p.exists())
                .unwrap_or_else(|| panic!("this host has no {name}"))
                .canonicalize()
                .unwrap()
        };
        let program = std::fs::read("/bin/true").unwrap();
        let loader = std::fs::read(Path::new("/lib64/ld-linux-x86-64.so.2").canonicalize().unwrap()).unwrap();
        let libc = std::fs::read(host("libc.so.6")).unwrap();
        let libgcc = std::fs::read(host("libgcc_s.so.1")).unwrap();
        let put = |tree: &Path, path: &str, bytes: &[u8]| {
            let at = tree.join(path.trim_start_matches('/'));
            std::fs::create_dir_all(at.parent().unwrap()).unwrap();
            std::fs::write(at, bytes).unwrap();
        };
        let tree = |name: &str| -> PathBuf {
            let t = root.join(name);
            put(&t, "/bin/busybox", &program);
            put(&t, "/bin/true", &program);
            put(&t, "/lib64/ld-linux-x86-64.so.2", &loader);
            put(&t, "/lib/libc.so.6", &libc);
            t
        };
        let run = |args: &[&str]| -> Output { Command::new("python3").arg("-I").arg(&checker).args(args).output().unwrap() };
        let check = |t: &Path| -> (bool, String) {
            let out = run(&["tree", t.to_str().unwrap(), "x86_64"]);
            (out.status.success(), String::from_utf8_lossy(&out.stdout).into_owned())
        };
        // Another machine: e_machine (bytes 18 and 19) set to AArch64's.
        let mut foreign = program.clone();
        foreign[18..20].copy_from_slice(&183u16.to_le_bytes());
        // Another loader: the interpreter's path rewritten in place.
        let mut other_loader = program.clone();
        let interp = b"/lib64/ld-linux-x86-64.so.2";
        let at = other_loader.windows(interp.len()).position(|w| w == interp).expect("/bin/true names its loader");
        let musl = b"/lib/ld-musl-x86_64.so.1\0\0\0";
        other_loader[at..at + interp.len()].copy_from_slice(musl);

        let good = tree("good");
        put(&good, "/lib/firmware/vendor/blob.bin", &foreign);
        let (ok, said) = check(&good);
        assert!(ok, "a program with its loader and its library starts: {said}");
        assert!(said.starts_with("every program starts: "), "{said}");

        let t = tree("no-library");
        std::fs::remove_file(t.join("lib/libc.so.6")).unwrap();
        let (ok, said) = check(&t);
        assert!(!ok && said.contains("/bin/true: needs libc.so.6, which is in none of /lib64, /lib, /usr/lib64, /usr/lib in the tree"), "{said}");

        let t = tree("no-loader");
        std::fs::remove_file(t.join("lib64/ld-linux-x86-64.so.2")).unwrap();
        let (ok, said) = check(&t);
        assert!(!ok && said.contains("/bin/true: its interpreter /lib64/ld-linux-x86-64.so.2 is not in the tree"), "{said}");

        let t = tree("another-loader");
        put(&t, "/usr/bin/stray", &other_loader);
        put(&t, "/lib/ld-musl-x86_64.so.1", &loader);
        let (ok, said) = check(&t);
        assert!(!ok && said.contains("/usr/bin/stray: its interpreter /lib/ld-musl-x86_64.so.1 is not the image's loader (/bin/busybox's)"), "{said}");

        let t = tree("old-library");
        put(&t, "/lib/libc.so.6", &libgcc);
        let (ok, said) = check(&t);
        assert!(!ok && said.contains("of libc.so.6, which the tree's libc.so.6 does not define"), "{said}");

        let t = tree("foreign");
        put(&t, "/usr/bin/arm", &foreign);
        let (ok, said) = check(&t);
        assert!(!ok && said.contains("/usr/bin/arm: built for AArch64, not for the image's x86-64"), "{said}");

        // Links are followed inside the tree, never on this host: an
        // absolute link to the tree's /usr/lib passes, one to this host's
        // own copy of the library does not.
        let t = tree("links-inside");
        std::fs::remove_file(t.join("lib/libc.so.6")).unwrap();
        put(&t, "/usr/lib/libc.so.6", &libc);
        symlink("/usr/lib/libc.so.6", t.join("lib/libc.so.6")).unwrap();
        let (ok, said) = check(&t);
        assert!(ok, "a link inside the tree is followed there: {said}");
        let t = tree("links-outside");
        std::fs::remove_file(t.join("lib/libc.so.6")).unwrap();
        symlink(host("libc.so.6"), t.join("lib/libc.so.6")).unwrap();
        let (ok, said) = check(&t);
        assert!(!ok && said.contains("needs libc.so.6"), "a link to this host's library is not followed out of the tree: {said}");

        // The static check: a program with no loader and no library passes.
        let mut fixed = vec![0u8; 64 + 56];
        fixed[..4].copy_from_slice(b"\x7fELF");
        fixed[4] = 2; // 64-bit
        fixed[5] = 1; // little-endian
        fixed[6] = 1;
        fixed[16..18].copy_from_slice(&2u16.to_le_bytes()); // ET_EXEC
        fixed[18..20].copy_from_slice(&62u16.to_le_bytes()); // x86-64
        fixed[32..40].copy_from_slice(&64u64.to_le_bytes()); // e_phoff
        fixed[54..56].copy_from_slice(&56u16.to_le_bytes()); // e_phentsize
        fixed[56..58].copy_from_slice(&1u16.to_le_bytes()); // e_phnum
        fixed[64..68].copy_from_slice(&1u32.to_le_bytes()); // PT_LOAD
        let init = root.join("init");
        std::fs::write(&init, &fixed).unwrap();
        let out = run(&["static", init.to_str().unwrap(), "x86_64"]);
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stdout));
        let out = run(&["static", "/bin/true", "x86_64"]);
        assert!(!out.status.success() && String::from_utf8_lossy(&out.stdout).contains("names the interpreter"));
        let out = run(&["static", init.to_str().unwrap(), "aarch64"]);
        assert!(!out.status.success(), "a static program of another machine is refused");

        // Where the image build asks: the rootfs's checks and the image
        // script right after cargo; the readelf and objdump lookups name no C library.
        let common = std::fs::read_to_string(repo.join("scripts/lib/image-common.sh")).unwrap();
        assert!(common.contains("\n    [ -n \"$triple\" ] && assert_rootfs_programs_load \"$BUILDROOT_DIR/output/target\" \"$triple\"\n"));
        assert!(common.contains("\n        assert_init_is_static \"target/$triple/release/embra-init\" \"$triple\"\n"));
        assert!(!common.contains("-buildroot-linux-musl-readelf") && !common.contains("-buildroot-linux-musl-objdump"));
        assert_eq!(common.matches("\"$(buildroot_tool readelf)\"").count(), 2);
        {
            let script = "scripts/build-image.sh";
            let text = std::fs::read_to_string(repo.join(script)).unwrap();
            let cargo = text.find("\n    cargo build ").unwrap();
            let check = text.find("assert_init_is_static \"target/").or_else(|| text.find("assert_init_is_static target/")).unwrap();
            assert!(cargo < check, "{script}: embra-init is checked right after cargo");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The image script builds Buildroot's toolchain before cargo runs, since
    /// it links the Rust programs against the image's glibc: on Linux only
    /// (a Mac hands the build to a Linux container first, with what was
    /// asked), the stand-ins and
    /// trunk, then the pinned kernel tarball (the toolchain's headers are
    /// its), the configuration and `make toolchain`, then the toolchain
    /// handed to cargo, the programs, embra-init alone and static, the
    /// read-back, the initramfs, the in-OS toolchain, and the rest of
    /// Buildroot last. One script builds both architectures: what differs
    /// between them is a row of the table at its head, and no step below
    /// the table names an architecture. The aarch64 script is that script
    /// with `--arch aarch64`.
    #[test]
    fn the_image_scripts_build_buildroots_toolchain_before_cargo_and_embra_init_static() {
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        {
            let name = "scripts/build-image.sh";
            let text = std::fs::read_to_string(repo.join(name)).unwrap();
            let at = |needle: &str| {
                assert_eq!(text.matches(needle).count(), 1, "{name}: `{needle}` once");
                text.find(needle).unwrap()
            };
            let order = [
                at("\nif [ \"$(uname)\" = \"Darwin\" ] || [ \"${EMBRA_BUILD_IN_CONTAINER:-}\" = 1 ]; then\n"),
                at("\n    export_builder_path_remaps "),
                at("trunk build --release --locked)"),
                at("\nstage_kernel_tarball \"$BUILDROOT_DIR\"\n"),
                at("\n    make BR2_EXTERNAL=\"$(pwd)/../buildroot\" "),
                at("\n    make -j\"$JOBS\" BR2_JLEVEL=\"$JOBS\" toolchain)\n"),
                at("\n    export_image_toolchain \"$RUST_TARGET\"\n"),
                at("\n    cargo build --release --locked --target \"$RUST_TARGET\" --workspace --exclude embra-init\n"),
                at("\n    cargo rustc --release --locked --target \"$RUST_TARGET\" -p embra-init --bin embra-init -- -C target-feature=+crt-static\n"),
                at("\n    assert_programs_name_no_builder_dir "),
                at("\n    assert_init_is_static \"target/$RUST_TARGET/release/embra-init\" \"$RUST_TARGET\"\n"),
                at("\nRUST_TARGET=\"$RUST_TARGET\" ./scripts/create_initramfs.sh\n"),
                at("\nstage_rust_toolchain \"$PWD/vendor/rust-toolchain\" \"$RUST_TARGET\"\n"),
                at("\n(cd \"$BUILDROOT_DIR\" && make -j\"$JOBS\" BR2_JLEVEL=\"$JOBS\")\n"),
                at("\nassert_rootfs_invariants \"$RUST_TARGET\"\n"),
            ];
            assert!(order.windows(2).all(|w| w[0] < w[1]), "{name}: {order:?}");
            assert_eq!(text.matches("BR2_JLEVEL=\"$JOBS\"").count(), 2, "{name}: two makes, the toolchain's and the rest");
            // The hand-off: with what was asked, and nothing of the build after it on that host.
            let handed = at("\n    build_in_linux_container \"$ARCH\" \"$BUILDROOT_ONLY\" \"$STORAGE_ENGINE\"\n    exit 0\nfi\n");
            assert!(order[0] < handed && handed < order[1], "{name}: the hand-off is the Darwin test's own block");
            // An unset knob is the container's default: the pins and the job count are read after the hand-off.
            assert!(handed < at("\n    BUILDROOT_VERSION=\"$BUILDROOT_PINNED_VERSION\"\n") && handed < at("\nJOBS=\"${JOBS:-$(nproc)}\"\n"), "{name}: the knobs' defaults come after the hand-off");
            assert!(handed < at("\nsource \"$(cd \"$(dirname \"$0\")\" && pwd)/lib/image-common.sh\"\n"), "{name}: the library is read on Linux alone");
            // Below the table and the reading of the arguments no line of code names an architecture.
            // (The slice begins with a line break and the line that reads the row, which names both in its message.)
            let steps = &text[at("\nimage_arch \"$ARCH\" || usage ")..];
            for (n, line) in steps.lines().enumerate().skip(2) {
                let code = line.split(" # ").next().unwrap_or(line);
                if line.trim_start().starts_with('#') {
                    continue;
                }
                for word in ["x86_64", "aarch64", "bzImage", "embra-nvidia", "embra-cuda", "run-qemu"] {
                    assert!(!code.contains(word), "{name}: a step names `{word}` (line {n} after the table): {line}");
                }
            }
        }
        // The aarch64 script is the one script with its flag.
        let shim = std::fs::read_to_string(repo.join("scripts/build-image-aarch64.sh")).unwrap();
        let code: Vec<&str> = shim.lines().filter(|l| !l.starts_with('#') && !l.trim().is_empty()).collect();
        assert_eq!(code, ["exec \"$(dirname \"$0\")/build-image.sh\" --arch aarch64 \"$@\""], "the aarch64 script is one line");
        assert!(shim.starts_with("#!/bin/bash\n"));
    }

    /// The embedding model has one name in the image: the recipe installs
    /// under it, the image script's check looks there, and the brain reads
    /// the model from it. It is no knob of the build: the script took a name
    /// from the environment for its check's path alone, so another name
    /// failed the finished image's check. The script refuses one before the
    /// first step that compiles.
    #[test]
    fn the_embedding_models_name_is_the_images_own_in_the_script_the_recipe_and_the_brain() {
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let read = |p: &str| std::fs::read_to_string(repo.join(p)).unwrap_or_else(|e| panic!("{p}: {e}"));
        let common = read("scripts/lib/image-common.sh");
        let name = common
            .lines()
            .find_map(|l| l.strip_prefix("EMBED_MODEL_NAME_PIN=\"").and_then(|rest| rest.strip_suffix('"')))
            .expect("the library pins the name");
        assert!(!name.is_empty());
        assert!(read("buildroot/package/embra-embedding-model/embra-embedding-model.mk").contains(&format!("\nEMBRA_EMBEDDING_MODEL_DIRNAME = {name}\n")), "the recipe's directory");
        assert!(read("crates/embra-brain/src/embedding/mod.rs").contains(&format!("Self::Local => \"{name}\",")), "the brain's name for the local model");
        assert!(common.contains("/usr/share/embra/models/$EMBED_MODEL_NAME_PIN\"\n"), "the check looks under the pinned name");
        assert!(!common.contains("${EMBED_MODEL_NAME:-"), "the library reads no name from the environment");
        let script = read("scripts/build-image.sh");
        assert!(!script.contains("${EMBED_MODEL_NAME:-bge"), "the script takes no default over the pin");
        let refusal = script.find("if [ -n \"${EMBED_MODEL_NAME:-}\" ] && [ \"$EMBED_MODEL_NAME\" != \"$EMBED_MODEL_NAME_PIN\" ]; then\n").expect("another name is refused");
        let first_step = script.find("\necho \"=== Step ").expect("the script's first step");
        assert!(refusal < first_step, "before anything is compiled");
        assert!(script.contains("\nEMBED_MODEL_NAME=\"$EMBED_MODEL_NAME_PIN\"\n"), "the stage's messages name the pinned model");
    }

    /// Every place that names the image's Rust target names the same C
    /// library, and it is the one the defconfigs build: the two rows of the
    /// image script's table, the recipes' EMBRAOS_RUST_TARGET (external.mk), the
    /// initramfs script's default, the installer ISO's release directory and
    /// the targets the toolchain file installs.
    #[test]
    fn the_image_triple_names_the_c_library_the_defconfigs_build() {
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let read = |p: &str| std::fs::read_to_string(repo.join(p)).unwrap();
        // The table's two rows, x86_64's first.
        let table = read("scripts/build-image.sh");
        let triples: Vec<String> = table.lines().filter_map(|l| l.trim_start().strip_prefix("RUST_TARGET=\"")).filter_map(|v| v.strip_suffix('"')).map(String::from).collect();
        assert_eq!(triples.len(), 2, "one triple a row of the table: {triples:?}");
        let (x86, arm) = (triples[0].clone(), triples[1].clone());
        for (arch, triple) in [("x86_64", &x86), ("aarch64", &arm)] {
            assert!(table.contains(&format!("        {arch})\n            RUST_TARGET=\"{triple}\"\n            BUILDROOT_DEFCONFIG=\"embraos_{arch}_defconfig\"\n")), "{arch}'s row names its triple and its defconfig");
        }
        let env = x86.strip_prefix("x86_64-unknown-linux-").expect("an x86_64 Linux triple").to_string();
        assert_eq!(arm, format!("aarch64-unknown-linux-{env}"), "both architectures, one C library");
        let symbol = match env.as_str() {
            "gnu" => "BR2_TOOLCHAIN_BUILDROOT_GLIBC=y",
            "musl" => "BR2_TOOLCHAIN_BUILDROOT_MUSL=y",
            other => panic!("no Buildroot toolchain for {other}"),
        };
        for defconfig in ["buildroot/configs/embraos_x86_64_defconfig", "buildroot/configs/embraos_aarch64_defconfig"] {
            assert!(read(defconfig).lines().any(|l| l == symbol), "{defconfig}: {symbol}");
        }
        assert!(read("buildroot/external.mk").contains(&format!("\nEMBRAOS_RUST_TARGET = $(if $(BR2_aarch64),{arm},{x86})\n")));
        assert!(read("scripts/create_initramfs.sh").contains(&format!("\nRUST_TARGET=\"${{RUST_TARGET:-{x86}}}\"\n")));
        assert!(read("scripts/lib/image-common.sh").contains(&format!(" triple=\"${{arch}}-unknown-linux-{env}\"\n")), "the installer ISO's release directory");
        let toolchain = read("rust-toolchain.toml");
        for t in [&x86, &arm] {
            assert!(toolchain.contains(&format!("\n    \"{t}\",")), "rust-toolchain.toml installs {t}");
        }
    }

    /// `stage_rust_toolchain` (scripts/lib/image-common.sh), run on stand-in
    /// tarballs served from a directory (`RUST_DIST_BASE=file://…`) and
    /// pinned in a stand-in pin file: the stage for the image's triple is
    /// made, kept while it is there, and replaced, not merged, when the
    /// triple or the version changes (a compiler built for musl finds no
    /// loader on a glibc image, nor the other way round); a tarball that
    /// does not match its pin, or has none, stops the staging before the
    /// stage is touched. The image script stages for its row's RUST_TARGET,
    /// each row's triple has its pin, and the rootfs's checks want the
    /// compiler of the image's triple.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_in_os_toolchain_is_staged_for_the_images_triple_and_replaced_for_another() {
        use std::os::unix::fs::PermissionsExt;
        use std::process::Command;
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let library = repo.join("scripts/lib/image-common.sh");
        let root = std::env::temp_dir().join(format!("embra-rust-stage-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (src, dist, stage, pins) = (root.join("src"), root.join("dist"), root.join("stage"), root.join("pins"));
        std::fs::create_dir_all(&dist).unwrap();
        // Each stand-in's install.sh makes what a real one makes under its
        // prefix: cargo and the triple's standard library, or wasm32's.
        let tarball = |name: &str, dirs: &[&str]| {
            let dir = src.join(name);
            std::fs::create_dir_all(&dir).unwrap();
            let mut script = String::from("#!/bin/sh\nfor a in \"$@\"; do case \"$a\" in --prefix=*) p=\"${a#--prefix=}\" ;; esac; done\n");
            for d in dirs {
                script.push_str(&format!("mkdir -p \"$p/{d}\"\n"));
            }
            if dirs.contains(&"bin") {
                script.push_str("printf '#!/bin/sh\\n' > \"$p/bin/cargo\"; chmod +x \"$p/bin/cargo\"\n");
            }
            std::fs::write(dir.join("install.sh"), script).unwrap();
            std::fs::set_permissions(dir.join("install.sh"), std::fs::Permissions::from_mode(0o755)).unwrap();
            let out = Command::new("tar").arg("-cJf").arg(dist.join(format!("{name}.tar.xz"))).arg("-C").arg(&src).arg(name).output().unwrap();
            assert!(out.status.success(), "tar: {}", String::from_utf8_lossy(&out.stderr));
        };
        let (gnu, musl, wasm) = ("rust-9.99.9-x86_64-unknown-linux-gnu", "rust-9.99.9-x86_64-unknown-linux-musl", "rust-std-9.99.9-wasm32-unknown-unknown");
        tarball(gnu, &["bin", "lib/rustlib/x86_64-unknown-linux-gnu/lib", "lib/rustlib/src/rust", "share/doc/rust", "share/man/man1"]);
        tarball(musl, &["bin", "lib/rustlib/x86_64-unknown-linux-musl/lib", "share/doc/rust"]);
        tarball(wasm, &["lib/rustlib/wasm32-unknown-unknown/lib"]);
        let sums = Command::new("sha256sum").args([format!("{gnu}.tar.xz"), format!("{musl}.tar.xz"), format!("{wasm}.tar.xz")]).current_dir(&dist).output().unwrap();
        assert!(sums.status.success());
        std::fs::write(&pins, &sums.stdout).unwrap();
        // Served, never pinned.
        tarball("rust-9.99.9-aarch64-unknown-linux-gnu", &["bin", "lib/rustlib/aarch64-unknown-linux-gnu/lib"]);
        let stage_for = |triple: &str| -> (bool, String) {
            let out = Command::new("bash")
                .arg("-c")
                .arg(r#"set -euo pipefail; BUILDROOT_DIR="$2"; RUST_TOOLCHAIN_VERSION=9.99.9; source "$1"; TOOLCHAIN_PINS="$3"; RUST_DIST_BASE="file://$4"; stage_rust_toolchain "$5" "$6""#)
                .arg("stage")
                .args([library.as_os_str(), root.as_os_str(), pins.as_os_str(), dist.as_os_str(), stage.as_os_str()])
                .arg(triple)
                .output()
                .unwrap();
            (out.status.success(), format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr)))
        };
        let has = |rel: &str| stage.join(rel).exists();

        let (ok, said) = stage_for("x86_64-unknown-linux-gnu");
        assert!(ok && said.contains(&format!("downloading {gnu}.tar.xz")) && said.contains(&format!("downloading {wasm}.tar.xz")), "{said}");
        assert!(has("bin/cargo") && has("lib/rustlib/x86_64-unknown-linux-gnu/lib") && has("lib/rustlib/wasm32-unknown-unknown/lib"), "{said}");
        assert!(!has("share/doc") && !has("share/man") && !has("lib/rustlib/src"), "the docs, the man pages and the sources are left out");
        assert_eq!(std::fs::read_to_string(stage.join("RUST_VERSION")).unwrap(), "9.99.9\n");

        let (ok, said) = stage_for("x86_64-unknown-linux-gnu");
        assert!(ok && said.contains("already staged (9.99.9 for x86_64-unknown-linux-gnu)") && !said.contains("downloading"), "kept: {said}");

        let (ok, said) = stage_for("x86_64-unknown-linux-musl");
        assert!(ok && said.contains("the staged toolchain is not the one for x86_64-unknown-linux-musl: staging it again") && said.contains(&format!("downloading {musl}.tar.xz")), "{said}");
        assert!(has("lib/rustlib/x86_64-unknown-linux-musl/lib") && !has("lib/rustlib/x86_64-unknown-linux-gnu"), "replaced, not merged");

        std::fs::write(stage.join("RUST_VERSION"), "9.99.8\n").unwrap();
        let (ok, said) = stage_for("x86_64-unknown-linux-musl");
        assert!(ok && said.contains(&format!("downloading {musl}.tar.xz")), "another version is staged again: {said}");

        // A tarball that does not match its pin, and one with no pin, stop
        // the staging and leave the stage as it was.
        let mut bytes = std::fs::read(dist.join(format!("{gnu}.tar.xz"))).unwrap();
        bytes.push(0);
        std::fs::write(dist.join(format!("{gnu}.tar.xz")), bytes).unwrap();
        let (ok, said) = stage_for("x86_64-unknown-linux-gnu");
        assert!(!ok && said.contains(&format!("ERROR: {gnu}.tar.xz does not match its pin")), "{said}");
        let (ok, said) = stage_for("aarch64-unknown-linux-gnu");
        assert!(!ok && said.contains("ERROR: no pinned sha256 for rust-9.99.9-aarch64-unknown-linux-gnu.tar.xz"), "{said}");
        assert!(has("lib/rustlib/x86_64-unknown-linux-musl/lib") && has("bin/cargo"), "the stage is untouched by a refused tarball");
        let _ = std::fs::remove_dir_all(&root);

        // The image script stages through the library for the triple it builds,
        // which the pin file has a line for, beside the wasm32 std.
        let common = std::fs::read_to_string(&library).unwrap();
        let version = common.lines().find_map(|l| l.strip_prefix("RUST_TOOLCHAIN_VERSION=\"${RUST_TOOLCHAIN_VERSION:-")).and_then(|v| v.strip_suffix("}\"")).expect("RUST_TOOLCHAIN_VERSION in the library");
        let pinned = std::fs::read_to_string(repo.join("scripts/rust-toolchain.sha256")).unwrap();
        let pinned_name = |name: &str| pinned.lines().any(|l| l.len() == 66 + name.len() && l.ends_with(&format!("  {name}")) && l[..64].bytes().all(|b| b.is_ascii_hexdigit()));
        assert!(pinned_name(&format!("rust-std-{version}-wasm32-unknown-unknown.tar.xz")));
        {
            let script = "scripts/build-image.sh";
            let text = std::fs::read_to_string(repo.join(script)).unwrap();
            let targets: Vec<&str> = text.lines().filter_map(|l| l.trim_start().strip_prefix("RUST_TARGET=\"")).filter_map(|v| v.strip_suffix('"')).collect();
            assert_eq!(targets.len(), 2, "{script}: a triple a row of the table");
            for target in &targets {
                assert!(pinned_name(&format!("rust-{version}-{target}.tar.xz")), "{script}: {target} has its pin");
                assert_eq!(text.matches(target).count(), 1, "{script}: {target} is written out once");
            }
            assert_eq!(text.matches("\n    stage_rust_toolchain \"$PWD/vendor/rust-toolchain\" \"$RUST_TARGET\"\n").count() + text.matches("\nstage_rust_toolchain \"$PWD/vendor/rust-toolchain\" \"$RUST_TARGET\"\n").count(), 1, "{script}: one staging, the library's");
            assert!(!text.contains("RUST_HOST=") && !text.contains("install.sh\" --prefix"), "{script}: no staging of its own");
            assert!(text.contains("\nassert_rootfs_invariants \"$RUST_TARGET\"\n"), "{script}: the rootfs is checked for its triple");
        }
        assert!(common.contains("\n    if [ -n \"$triple\" ] && [ ! -d \"$RUST_IN_TARGET/lib/rustlib/$triple\" ]; then\n"), "the rootfs's checks want the compiler of the image's triple");
    }

    /// A program of the OS is named in nine places beside its crate, and a
    /// place that lacks it says nothing: Buildroot drops a
    /// `BR2_PACKAGE_*=y` line whose symbol it does not know and the build
    /// succeeds, and a list of CI's that leaves a program out checks the
    /// others. The programs are the recipes that install a file of the
    /// workspace's release directory. Each is a member of the workspace,
    /// sourced from `buildroot/Config.in`, selected by both defconfigs, in
    /// the image script's two lists (the dirclean loop and
    /// `remove_stale_package_dirs`) and in the three lists of CI's cross
    /// jobs. The two that no boot starts by itself, the updater and the
    /// swarm service, are what the image check refuses a root filesystem
    /// without: a boot without one of the others says so itself.
    #[test]
    fn every_program_of_the_os_is_in_every_list_a_program_is_in() {
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let read = |path: &str| std::fs::read_to_string(repo.join(path)).unwrap_or_else(|e| panic!("{path}: {e}"));
        let mut programs: Vec<String> = Vec::new();
        for entry in std::fs::read_dir(repo.join("buildroot/package")).unwrap().flatten() {
            let name = entry.file_name().into_string().unwrap();
            let Ok(recipe) = std::fs::read_to_string(entry.path().join(format!("{name}.mk"))) else { continue };
            if !recipe.contains("_SITE = $(BR2_EXTERNAL_EMBRAOS_PATH)/../target/$(EMBRAOS_RUST_TARGET)/release\n") {
                continue;
            }
            let place = if name == "embrad" { "sbin" } else { "usr/bin" };
            assert!(recipe.contains(&format!("\t$(INSTALL) -D -m 0755 $(@D)/{name} $(TARGET_DIR)/{place}/{name}\n")), "{name}: its recipe installs /{place}/{name}");
            programs.push(name);
        }
        programs.sort();
        assert_eq!(programs, ["embra-apid", "embra-brain", "embra-console", "embra-qnmd", "embra-swarmd", "embra-trustd", "embra-update", "embra-web", "embrad", "wardsondb"], "the programs the image carries");
        assert_eq!(crate::swarm::PROGRAM, format!("/usr/bin/{}", crate::swarm::SERVICE_NAME), "the contract names the file the recipe installs");
        assert!(programs.iter().any(|program| program == crate::swarm::SERVICE_NAME));

        // The words of a shell statement from `start` to the end of its
        // last continued line.
        let words_after = |text: &str, path: &str, start: &str| -> Vec<String> {
            let rest = text.split(start).nth(1).unwrap_or_else(|| panic!("{path}: no `{start}`"));
            let mut words = Vec::new();
            for line in rest.lines() {
                let continued = line.trim_end().ends_with('\\');
                let line = line.split("; do").next().unwrap_or(line);
                words.extend(line.split_whitespace().filter(|word| *word != "\\").map(str::to_string));
                if !continued {
                    break;
                }
            }
            words
        };
        let (manifest, sourced, script, ci) = (read("Cargo.toml"), read("buildroot/Config.in"), read("scripts/build-image.sh"), read(".gitlab-ci.yml"));
        let cleaned = words_after(&script, "build-image.sh", "\n    for pkg in ");
        let stale = words_after(&script, "build-image.sh", "\nremove_stale_package_dirs \"$BUILDROOT_DIR\" ");
        let ci_lists: Vec<Vec<String>> = ci.split("      for bin in ").skip(1).map(|rest| rest.split("; do").next().unwrap().split_whitespace().map(str::to_string).collect()).collect();
        assert_eq!(ci_lists.len(), 3, "CI's cross jobs read three lists of programs");
        for program in &programs {
            let symbol = format!("BR2_PACKAGE_{}", program.to_uppercase().replace('-', "_"));
            assert!(manifest.contains(&format!("\n    \"crates/{program}\",\n")), "{program}: a member of the workspace");
            assert!(read(&format!("buildroot/package/{program}/Config.in")).starts_with(&format!("config {symbol}\n")), "{program}: its Config.in declares {symbol}");
            assert!(sourced.contains(&format!("\nsource \"$BR2_EXTERNAL_EMBRAOS_PATH/package/{program}/Config.in\"\n")), "{program}: sourced from buildroot/Config.in");
            for defconfig in ["buildroot/configs/embraos_x86_64_defconfig", "buildroot/configs/embraos_aarch64_defconfig"] {
                assert!(read(defconfig).contains(&format!("\n{symbol}=y\n")), "{program}: selected by {defconfig}");
            }
            assert!(cleaned.contains(program), "{program}: in the image script's dirclean loop");
            assert!(stale.contains(program), "{program}: in the image script's remove_stale_package_dirs");
            for (n, list) in ci_lists.iter().enumerate() {
                assert!(list.contains(program), "{program}: in CI's list {} of programs", n + 1);
            }
        }
        // CI names nothing else but the initramfs's init, which no recipe installs.
        for list in &ci_lists {
            let others: Vec<&String> = list.iter().filter(|name| !programs.contains(name)).collect();
            assert!(others.is_empty() || others == ["embra-init"], "CI checks a program the image does not carry: {others:?}");
        }
        let checks = read("scripts/lib/image-common.sh");
        for program in ["embra-update", crate::swarm::SERVICE_NAME, "embra-qnmd"] {
            assert!(checks.contains(&format!("\n    [ -x \"$tgt/usr/bin/{program}\" ] ")), "the image check refuses a root filesystem without {program}");
        }
    }

    /// `clean_output_of_another_libc` (scripts/lib/image-common.sh), run on
    /// stand-in Buildroot trees: an output whose compiler was built for
    /// another C library than the defconfig names is removed whole and its
    /// downloads stay; an output of the same C library, and one with no
    /// compiler yet, are left as they are; a defconfig that names neither
    /// stops the build and removes nothing. The image script calls it.
    #[cfg(unix)]
    #[test]
    fn an_output_built_for_another_c_library_is_removed_and_one_built_for_the_same_is_kept() {
        use std::path::PathBuf;
        use std::process::{Command, Output};
        const SHELL: &str = r#"set -euo pipefail; BUILDROOT_DIR="$2"; source "$1"; clean_output_of_another_libc "$2" "$3""#;
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let library = repo.join("scripts/lib/image-common.sh");
        let root = std::env::temp_dir().join(format!("embra-libc-switch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let defconfig = |name: &str, line: &str| -> PathBuf {
            let path = root.join(name);
            std::fs::write(&path, format!("BR2_x86_64=y\n{line}\nBR2_TOOLCHAIN_BUILDROOT_CXX=y\n")).unwrap();
            path
        };
        let glibc = defconfig("glibc_defconfig", "BR2_TOOLCHAIN_BUILDROOT_GLIBC=y");
        let musl = defconfig("musl_defconfig", "BR2_TOOLCHAIN_BUILDROOT_MUSL=y");
        let neither = defconfig("neither_defconfig", "# BR2_TOOLCHAIN_BUILDROOT_GLIBC is not set");
        let output = |name: &str, gcc: Option<&str>| -> PathBuf {
            let br = root.join(name);
            std::fs::create_dir_all(br.join("output/build/busybox-1.37.0")).unwrap();
            std::fs::create_dir_all(br.join("dl/busybox")).unwrap();
            std::fs::write(br.join("dl/busybox/busybox-1.37.0.tar.bz2"), "tarball").unwrap();
            if let Some(gcc) = gcc {
                std::fs::create_dir_all(br.join("output/host/bin")).unwrap();
                std::fs::write(br.join("output/host/bin").join(gcc), "").unwrap();
            }
            br
        };
        let run = |br: &Path, defconfig: &Path| -> Output {
            Command::new("bash")
                .args(["-c", SHELL, "clean"])
                .arg(&library)
                .arg(br)
                .arg(defconfig)
                .output()
                .unwrap()
        };
        let said = |out: &Output| format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));

        let br = output("musl-output", Some("x86_64-buildroot-linux-musl-gcc"));
        let out = run(&br, &glibc);
        assert!(out.status.success(), "{}", said(&out));
        assert!(!br.join("output").exists(), "a musl output under a glibc defconfig is removed");
        assert!(br.join("dl/busybox/busybox-1.37.0.tar.bz2").exists(), "the downloads stay");
        assert!(said(&out).contains("built for another C library (musl; the defconfig names gnu)"), "{}", said(&out));

        let br = output("gnu-output", Some("x86_64-buildroot-linux-gnu-gcc"));
        let out = run(&br, &glibc);
        assert!(out.status.success(), "{}", said(&out));
        assert!(br.join("output/build/busybox-1.37.0").exists(), "an output of the defconfig's C library stays");
        assert_eq!(said(&out), "", "nothing is said when nothing is removed");
        let out = run(&br, &musl);
        assert!(out.status.success(), "{}", said(&out));
        assert!(!br.join("output").exists(), "the switch back removes the glibc output");

        let br = output("aarch64-output", Some("aarch64-buildroot-linux-musl-gcc"));
        assert!(run(&br, &glibc).status.success());
        assert!(!br.join("output").exists(), "the aarch64 compiler's name is read the same way");

        let br = output("no-compiler", None);
        let out = run(&br, &glibc);
        assert!(out.status.success(), "{}", said(&out));
        assert!(br.join("output/build/busybox-1.37.0").exists(), "an output with no compiler built nothing against a C library");

        let br = output("unreadable-defconfig", Some("x86_64-buildroot-linux-gnu-gcc"));
        let out = run(&br, &neither);
        assert!(!out.status.success(), "a defconfig that names neither C library stops the build");
        assert!(said(&out).contains("names neither BR2_TOOLCHAIN_BUILDROOT_GLIBC=y nor BR2_TOOLCHAIN_BUILDROOT_MUSL=y"), "{}", said(&out));
        assert!(br.join("output/build/busybox-1.37.0").exists(), "and nothing is removed");

        {
            let (script, defconfig) = ("scripts/build-image.sh", "\"buildroot/configs/$BUILDROOT_DEFCONFIG\"");
            let text = std::fs::read_to_string(repo.join(script)).unwrap();
            let call = format!("\nclean_output_of_another_libc \"$BUILDROOT_DIR\" {defconfig}\n");
            let at = text.find(&call).unwrap_or_else(|| panic!("{script} calls clean_output_of_another_libc for its defconfig"));
            let switch = text.find("\ntake_buildroot \"$BUILDROOT_DIR\" ").unwrap();
            let make = text.find("make BR2_EXTERNAL=\"$(pwd)/../buildroot\" ").unwrap();
            assert!(switch < at && at < make, "{script}: after the version's checkout, before Buildroot's make");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Mesa is the version buildroot/override.mk names, over Buildroot's own:
    /// both defconfigs read the file, the version carries the fixes from
    /// 26.0.4 on and Mesa's own EGL change (26.0.8, 26.1.1, 26.2.0 on), the
    /// image's check reads the same line, and the host tools of the x86_64
    /// drivers are prerequisites of Mesa's configure step by a rule of their
    /// own (an append to MESA3D_DEPENDENCIES in external.mk orders nothing:
    /// Buildroot expands a recipe's dependencies into prerequisites when it
    /// reads it), and the host's build of Mesa takes the RTTI of the LLVM it
    /// is built with (Mesa refuses another, and the recipe passes it to the
    /// target's build alone). The tarball's hashes are
    /// each_version_override_mk_sets_has_its_tarballs_hashes's.
    #[test]
    fn the_tree_carries_mesa_at_the_version_its_override_names() {
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let read = |p: &str| std::fs::read_to_string(repo.join(p)).unwrap_or_else(|e| panic!("{p}: {e}"));
        let override_mk = read("buildroot/override.mk");
        let versions: Vec<&str> = override_mk.lines().filter_map(|l| l.strip_prefix("override MESA3D_VERSION = ")).collect();
        assert_eq!(versions.len(), 1, "one Mesa version in override.mk: {versions:?}");
        let version = versions[0].trim();
        let parts: Vec<u32> = version.split('.').map(|n| n.parse().expect("a numeric version")).collect();
        assert_eq!(parts.len(), 3, "Mesa {version}: major.minor.patch");
        // The GPU work needs 26.0.4's fixes, and the software display console
        // Mesa's own EGL change, which reached 26.0.8, 26.1.1 and 26.2.0: a
        // software GBM device has no render node and is offered no
        // EGL_WL_bind_wayland_display, whose bind crashed in strdup(NULL).
        let carried = match (parts[0], parts[1]) {
            (26, 0) => parts[2] >= 8,
            (26, 1) => parts[2] >= 1,
            (major, minor) => (major, minor) >= (26, 2),
        };
        assert!(carried, "Mesa {version}: 26.0.4's fixes and the EGL change of 26.0.8, 26.1.1 and 26.2.0");
        for defconfig in ["buildroot/configs/embraos_x86_64_defconfig", "buildroot/configs/embraos_aarch64_defconfig"] {
            assert!(read(defconfig).lines().any(|l| l == "BR2_PACKAGE_OVERRIDE_FILE=\"$(BR2_EXTERNAL_EMBRAOS_PATH)/override.mk\""), "{defconfig} reads override.mk");
            assert!(read(defconfig).lines().any(|l| l == "BR2_PACKAGE_LIBGLVND=y"), "{defconfig}: EGL through glvnd");
        }
        assert!(read("scripts/lib/image-common.sh").contains("s/^override MESA3D_VERSION = \\([0-9][0-9.]*\\)$/\\1/p"), "the image's check reads override.mk's line");
        let external = read("buildroot/external.mk");
        assert!(external.contains("\n$(MESA3D_TARGET_CONFIGURE): | $(EMBRAOS_MESA3D_HOST_TOOLS) elfutils\n"), "the host tools and elfutils order Mesa's configure step");
        assert!(external.contains("\nEMBRAOS_MESA3D_HOST_TOOLS = host-mesa3d "), "host-mesa3d is among them");
        assert!(
            external.contains("\nHOST_MESA3D_CONF_OPTS += -Dcpp_rtti=$(if $(BR2_PACKAGE_LLVM_RTTI),true,false)\n"),
            "the host's Mesa is built with the RTTI of the LLVM it is built with"
        );
        assert!(external.contains("\t-Dvulkan-manifest-per-architecture=false\n"), "one Vulkan manifest a driver, named without the architecture");
    }

    /// One Mesa for both architectures. The drivers Kconfig cannot give the
    /// image are external.mk's, under no condition of an architecture; both
    /// defconfigs ask for the two that Kconfig can (llvmpipe, virgl) and for
    /// what Kconfig's radeonsi would have selected, and for none of the
    /// symbols whose driver external.mk adds (a driver named twice stops
    /// meson, and Kconfig's iris brings the OpenCL compiler into the image);
    /// and the image check holds a root filesystem to exactly that list.
    #[test]
    fn both_architectures_ask_for_one_set_of_mesa_drivers_and_the_image_check_holds_them_to_it() {
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let read = |p: &str| std::fs::read_to_string(repo.join(p)).unwrap_or_else(|e| panic!("{p}: {e}"));
        let external = read("buildroot/external.mk");
        let block = external.split("# Mesa's drivers for a GPU, which Kconfig cannot give this image").nth(1).expect("the block's first line").split("\n# The kernel's banner").next().expect("its end");
        assert!(!block.contains("ifeq") && !block.contains("ifneq"), "no condition of an architecture in Mesa's block");
        let added: Vec<&str> = block.lines().find_map(|l| l.strip_prefix("MESA3D_GALLIUM_DRIVERS-y += ")).expect("the drivers external.mk adds").split_whitespace().collect();
        assert_eq!(added, ["radeonsi", "iris", "svga"]);
        assert!(block.contains("\nHOST_MESA3D_GALLIUM_DRIVERS-y += iris\n"), "the host's Mesa compiles iris's kernels");
        assert!(block.contains("\t-Dvulkan-drivers=intel,amd,virtio \\\n"), "the Vulkan drivers");
        // Venus takes its protocol from a meson wrap, and Buildroot's meson
        // downloads nothing: the tag's archive is a download of Mesa's
        // recipe, unpacked after Mesa into the directory the wrap names, and
        // its sha256 stands in the hash file Buildroot reads beside Mesa's.
        let protocol = block.lines().find_map(|l| l.strip_prefix("EMBRAOS_VENUS_PROTOCOL_VERSION = ")).expect("the protocol's version");
        assert!(protocol.split('.').count() == 3 && protocol.bytes().all(|b| b.is_ascii_digit() || b == b'.'), "{protocol}");
        for line in [
            "EMBRAOS_VENUS_PROTOCOL_SOURCE = venus-protocol-v$(EMBRAOS_VENUS_PROTOCOL_VERSION).tar.gz",
            "MESA3D_EXTRA_DOWNLOADS += https://gitlab.freedesktop.org/virgl/venus-protocol/-/archive/v$(EMBRAOS_VENUS_PROTOCOL_VERSION)/$(EMBRAOS_VENUS_PROTOCOL_SOURCE)",
            "\tmkdir -p $(@D)/subprojects/venus-protocol-$(EMBRAOS_VENUS_PROTOCOL_VERSION)",
            "\t$(ZCAT) $(MESA3D_DL_DIR)/$(EMBRAOS_VENUS_PROTOCOL_SOURCE) | \\",
            "\t\t$(TAR) --strip-components=1 -C $(@D)/subprojects/venus-protocol-$(EMBRAOS_VENUS_PROTOCOL_VERSION) $(TAR_OPTIONS) -",
            "MESA3D_POST_EXTRACT_HOOKS += EMBRAOS_MESA3D_STAGE_VENUS_PROTOCOL",
        ] {
            assert!(block.lines().any(|l| l == line), "buildroot/external.mk lacks the line `{line}`");
        }
        let hashes = read("buildroot/patches/mesa3d/mesa3d.hash");
        let pinned: Vec<&str> = hashes.lines().filter(|l| l.ends_with(&format!("  venus-protocol-v{protocol}.tar.gz"))).collect();
        assert_eq!(pinned.len(), 1, "one sha256 line for the protocol's archive at {protocol}");
        let hash = pinned[0].strip_prefix("sha256  ").and_then(|l| l.split("  ").next()).unwrap_or("");
        assert!(hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()), "{hash:?}");
        assert_eq!(hashes.lines().filter(|l| l.contains("venus-protocol-v")).count(), 1, "and for no other version");
        assert!(block.contains("\nMESA3D_DEPENDENCIES += $(EMBRAOS_MESA3D_HOST_TOOLS) elfutils\n"), "elfutils is a dependency where Kconfig's radeonsi would have made it one");
        let kconfig = ["LLVMPIPE", "VIRGL"];
        for defconfig in ["buildroot/configs/embraos_x86_64_defconfig", "buildroot/configs/embraos_aarch64_defconfig"] {
            let text = read(defconfig);
            let has = |line: &str| text.lines().any(|l| l == line);
            let drivers: Vec<&str> = text.lines().filter_map(|l| l.strip_prefix("BR2_PACKAGE_MESA3D_GALLIUM_DRIVER_").and_then(|r| r.strip_suffix("=y"))).collect();
            assert_eq!(drivers, kconfig, "{defconfig}: Kconfig's drivers, and no symbol of a driver external.mk adds");
            assert!(!text.contains("BR2_PACKAGE_MESA3D_VULKAN_DRIVER_"), "{defconfig}: the Vulkan drivers are external.mk's");
            for wanted in ["BR2_PACKAGE_LIBDRM_AMDGPU=y", "BR2_PACKAGE_LIBDRM_RADEON=y", "BR2_PACKAGE_LLVM_AMDGPU=y", "BR2_PACKAGE_ELFUTILS=y", "BR2_PACKAGE_VULKAN_LOADER=y", "BR2_PACKAGE_MESA3D_LLVM=y"] {
                assert!(has(wanted), "{defconfig} lacks {wanted}");
            }
        }
        let script = read("scripts/lib/image-common.sh");
        let lines: Vec<&str> = script.lines().filter(|l| l.trim_start().starts_with("gallium=\"")).collect();
        assert_eq!(lines.len(), 1, "one line of drivers for both architectures: {lines:?}");
        let list = |key: &str| -> Vec<&str> { lines[0].split(&format!("{key}=\"")).nth(1).and_then(|r| r.split('"').next()).expect("the list").split(',').collect() };
        let mut held: Vec<&str> = list("gallium");
        let mut asked: Vec<String> = kconfig.iter().map(|d| d.to_lowercase()).chain(added.iter().map(|d| d.to_string())).collect();
        held.sort_unstable();
        asked.sort_unstable();
        assert_eq!(held, asked, "the image check's Gallium list is what the defconfigs and external.mk ask for");
        assert_eq!(list("vulkan"), ["intel", "amd", "virtio"]);
        // The words embrad knows a virtual machine's Vulkan device by are
        // the ones the image check looks for in the Venus driver's library.
        let words = crate::native_model::VENUS_DEVICE_PREFIX;
        assert_eq!(script.matches(&format!("grep -a -q -F '{words}' \"$tgt$lib\"")).count(), 1, "the image check looks for `{words}` in the driver's library");
    }

    /// Each version buildroot/override.mk sets over Buildroot's own has its
    /// tarball's sha256 and sha512 in the hash file Buildroot reads beside the
    /// recipe's, buildroot/patches/<package>/<package>.hash (the package's
    /// directory is its variable's name in lower case, `_` as `-`): without
    /// them the build stops at the download, hours in. The file sets versions
    /// and nothing else, so a misspelt line cannot pass unchecked. OpenSSH's
    /// recipe has its version in two parts and makes its CPE id of them, by
    /// which the advisories are looked up: both are set, and the whole is not.
    /// No other recipe here has parts, and a part it does not have would
    /// leave Buildroot's own version in the image without a word.
    #[test]
    fn each_version_override_mk_sets_has_its_tarballs_hashes() {
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let read = |p: &str| std::fs::read_to_string(repo.join(p)).unwrap_or_else(|e| panic!("{p}: {e}"));
        let mut versions: Vec<(String, String)> = Vec::new();
        let mut halves: Vec<String> = Vec::new();
        for line in read("buildroot/override.mk").lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')) {
            let set = line.strip_prefix("override ").and_then(|l| l.split_once(" = ")).and_then(|(name, value)| Some((name.split_once("_VERSION")?, value)));
            match set {
                Some(((name, ""), version)) if name != "OPENSSH" => {
                    assert!(version.split('.').all(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit())), "{name}: a dotted numeric version, not {version:?}");
                    versions.push((name.to_string(), version.to_string()));
                }
                Some((("OPENSSH", "_MAJOR"), version)) => halves.push(version.to_string()),
                Some((("OPENSSH", "_MINOR"), rest)) => {
                    let version = halves.pop().unwrap_or_else(|| panic!("{line:?}: the first part of the version stands in front of it")) + rest;
                    // `10.7p2`: the portable release's number behind the version.
                    assert!(version.split(['.', 'p']).count() == 3 && version.split(['.', 'p']).all(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit())), "OpenSSH: {version:?}");
                    versions.push(("OPENSSH".to_string(), version));
                }
                _ => panic!("override.mk sets versions alone: {line:?}"),
            }
        }
        assert!(halves.is_empty(), "a version without its second part: {halves:?}");
        let mut packages = Vec::new();
        for (name, version) in &versions {
            let package = name.to_ascii_lowercase().replace('_', "-");
            let hashes = read(&format!("buildroot/patches/{package}/{package}.hash"));
            let tarball = format!("-{version}.tar.");
            for (kind, len) in [("sha256", 64), ("sha512", 128)] {
                let found: Vec<&str> = hashes
                    .lines()
                    .filter_map(|l| {
                        let f: Vec<&str> = l.split_whitespace().collect();
                        (f.len() == 3 && f[0] == kind && f[2].contains(&tarball)).then_some(f[1])
                    })
                    .collect();
                assert!(found.len() == 1 && found[0].len() == len && found[0].chars().all(|c| c.is_ascii_hexdigit()), "{kind} of {package} {version} in {package}.hash: {found:?}");
            }
            packages.push(package);
        }
        assert!(packages.iter().any(|p| p == "mesa3d"), "override.mk sets Mesa: {packages:?}");
    }

    /// `clean_packages_with_changed_config` (scripts/lib/image-common.sh), run
    /// on a stand-in Buildroot tree whose make answers printvars and dirclean:
    /// a built package with no stamp is cleaned once, a directory another
    /// version left goes with it, a package whose options stand is kept, one
    /// whose configure options changed builds again, one not built gets its
    /// stamp and nothing else, and a name Buildroot has no package of stops
    /// the run (printvars gives every recipe's version, selected or not).
    #[cfg(unix)]
    #[test]
    fn a_package_whose_options_changed_builds_again_and_one_whose_options_stand_is_kept() {
        use std::process::Command;
        const SHELL: &str = r#"set -euo pipefail; BUILDROOT_DIR="$2"; source "$1"; clean_packages_with_changed_config "$2""#;
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let library = repo.join("scripts/lib/image-common.sh");
        let br = std::env::temp_dir().join(format!("embra-config-stamp-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&br);
        std::fs::create_dir_all(br.join("output/build")).unwrap();
        std::fs::write(
            br.join("Makefile"),
            "include opts.mk\nprintvars:\n\t@printf '%s\\n' $(foreach v,$(VARS),\"$(v)='$($(v))'\")\nmesa3d-dirclean:\n\trm -rf output/build/mesa3d-$(MESA3D_VERSION)\nllvm-dirclean:\n\trm -rf output/build/llvm-$(LLVM_VERSION)\n%-dirclean:\n\t@true\n",
        )
        .unwrap();
        let opts = |mesa_opts: &str, glvnd_version: &str| {
            std::fs::write(
                br.join("opts.mk"),
                format!(
                    "MESA3D_VERSION = 26.0.8\nMESA3D_CONF_OPTS = {mesa_opts}\nMESA3D_DEPENDENCIES = llvm libdrm\nHOST_MESA3D_VERSION = 26.0.8\nLLVM_VERSION = 21.1.8\nLLVM_CONF_OPTS = -DLLVM_TARGETS_TO_BUILD=X86;AMDGPU\nHOST_LLVM_VERSION = 21.1.8\nLIBDRM_VERSION = 2.4.131\nLIBGLVND_VERSION = {glvnd_version}\n"
                ),
            )
            .unwrap()
        };
        let dir = |name: &str| br.join("output/build").join(name);
        let run = || {
            let out = Command::new("bash").arg("-c").arg(SHELL).arg("bash").arg(&library).arg(&br).output().unwrap();
            (out.status.success(), format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr)))
        };

        // Built before the stamps: Mesa of an earlier version, LLVM; both clean once.
        opts("-Dgallium-drivers=llvmpipe", "1.7.0");
        std::fs::create_dir_all(dir("mesa3d-26.0.1")).unwrap();
        std::fs::create_dir_all(dir("llvm-21.1.8")).unwrap();
        let (ok, said) = run();
        assert!(ok, "{said}");
        assert!(said.contains("options: mesa3d is not built with") && said.contains("options: llvm is not built with"), "{said}");
        assert!(said.contains("mesa3d-26.0.1 outlived make mesa3d-dirclean"), "{said}");
        assert!(!dir("mesa3d-26.0.1").exists() && !dir("llvm-21.1.8").exists());
        assert!(!said.contains("options: libglvnd") && br.join("output/build/.embraos-config-libglvnd").exists(), "not built: a stamp alone");

        // Rebuilt with the same options: nothing is cleaned.
        std::fs::create_dir_all(dir("mesa3d-26.0.8")).unwrap();
        std::fs::create_dir_all(dir("llvm-21.1.8")).unwrap();
        let (ok, said) = run();
        assert!(ok && !said.contains("options:"), "{said}");
        assert!(dir("mesa3d-26.0.8").exists() && dir("llvm-21.1.8").exists());

        // Mesa's configure options change: Mesa builds again, LLVM stays.
        opts("-Dgallium-drivers=llvmpipe,radeonsi", "1.7.0");
        let (ok, said) = run();
        assert!(ok && said.contains("options: mesa3d is not built with") && !said.contains("options: llvm"), "{said}");
        assert!(!dir("mesa3d-26.0.8").exists() && dir("llvm-21.1.8").exists());

        // A stamped name with no recipe behind it stops the run.
        opts("-Dgallium-drivers=llvmpipe,radeonsi", "");
        let (ok, said) = run();
        assert!(!ok && said.contains("names no version of libglvnd"), "{said}");
        let _ = std::fs::remove_dir_all(&br);
    }

    /// No shell script of the tree pipes a text into a `grep -q`. The scripts
    /// run under pipefail; a grep that has found its line ends at once, and
    /// bash's printf and echo write a line at a time, so the writer can die
    /// of the closed pipe (SIGPIPE) while grep holds a match. The pipeline's
    /// status is then the writer's: a check for something wanted fails, and
    /// a check for something forbidden passes. The text goes into a variable
    /// and is read as a here-string.
    #[test]
    fn no_script_pipes_a_text_into_a_grep_that_stops_at_its_first_match() {
        let found = lines_of_the_scripts(pipes_into_a_quiet_grep);
        assert!(found.is_empty(), "a text is piped into grep -q (hold it in a variable and read it as a here-string):\n{}", found.join("\n"));
    }

    /// The lines of the tree's shell scripts, comments left out, that `is` says yes to: each with its place.
    fn lines_of_the_scripts(is: fn(&str) -> bool) -> Vec<String> {
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let mut walk = vec![repo.join("scripts"), repo.join("buildroot/board/embraos")];
        let (mut scripts, mut found) = (0, Vec::new());
        while let Some(dir) = walk.pop() {
            for entry in std::fs::read_dir(&dir).unwrap_or_else(|e| panic!("{}: {e}", dir.display())).flatten() {
                let path = entry.path();
                if path.is_dir() {
                    walk.push(path);
                    continue;
                }
                if path.extension().is_none_or(|e| e != "sh") {
                    continue;
                }
                scripts += 1;
                let text = std::fs::read_to_string(&path).unwrap();
                for (n, line) in text.lines().enumerate() {
                    let code = line.split_once(" # ").map_or(line, |(code, _)| code);
                    if !code.trim_start().starts_with('#') && is(code) {
                        found.push(format!("{}:{}: {}", path.strip_prefix(&repo).unwrap_or(&path).display(), n + 1, line.trim()));
                    }
                }
            }
        }
        assert!(scripts >= 20, "the scripts were read: {scripts}");
        found
    }

    /// Whether a line of shell takes a listing into a variable and would end
    /// its script where the listing finds nothing: an `ls` whose name matches
    /// nothing fails, and under errexit and pipefail so does the assignment,
    /// before the line that says what is missing.
    fn ends_on_an_empty_listing(code: &str) -> bool {
        code.split_once("=\"$(").is_some_and(|(_, listing)| (listing.starts_with("ls ") || (listing.starts_with("cd ") && listing.contains("&& ls"))) && !listing.contains("|| true)"))
    }

    /// A listing that finds nothing is an answer, and the build has words for
    /// it: a kernel without its modules, a launcher without its library, a
    /// firmware tree that is not there. The two lists of modules are asked of
    /// trees without one.
    #[cfg(unix)]
    #[test]
    fn a_listing_that_finds_nothing_ends_no_build_without_a_word() {
        assert!(ends_on_an_empty_listing(r#"FW="$(ls -d "$DIR"/linux-firmware-*/ 2>/dev/null | head -n1)""#));
        assert!(ends_on_an_empty_listing(r#"    have="$(cd "$tgt/lib" 2>/dev/null && ls | sort)""#));
        assert!(!ends_on_an_empty_listing(r#"FW="$(ls -d "$DIR"/linux-firmware-*/ 2>/dev/null | head -n1 || true)""#));
        let found = lines_of_the_scripts(ends_on_an_empty_listing);
        assert!(found.is_empty(), "a listing that finds nothing ends the script before its message (`|| true` inside the substitution):\n{}", found.join("\n"));
        let board = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../buildroot/board/embraos");
        let tree = std::env::temp_dir().join(format!("embra-boot-no-modules-{}", std::process::id()));
        std::fs::create_dir_all(tree.join("kernel")).unwrap();
        for (file, function) in [("wireless.sh", "embraos_wireless_modules"), ("gpu.sh", "embraos_gpu_modules")] {
            let script = format!("set -euo pipefail; . '{0}/wireless.sh'; . '{0}/{file}'; n=\"$({function} '{1}' | wc -l)\"; echo \"found $n\"", board.display(), tree.display());
            let out = std::process::Command::new("bash").args(["-c", &script]).output().unwrap();
            assert_eq!(String::from_utf8_lossy(&out.stdout).split_whitespace().collect::<Vec<_>>(), ["found", "0"], "{function}: {}", String::from_utf8_lossy(&out.stderr));
        }
        std::fs::remove_dir_all(&tree).unwrap();
    }

    /// Whether a line of shell pipes into a grep that is told to be quiet:
    /// `| grep`, `| egrep` or `| fgrep` (with or without the space) whose
    /// options, up to its pattern, have a `q` among a dash's letters (`-q`,
    /// `-qx`, `-E -q`, `-iq`) or are `--quiet` or `--silent`. An option's
    /// own argument is read as an option when it begins with a dash: the
    /// scan errs towards finding one.
    fn pipes_into_a_quiet_grep(code: &str) -> bool {
        let mut rest = code;
        while let Some(at) = rest.find('|') {
            rest = &rest[at + 1..];
            if rest.starts_with('|') {
                // `||`: no pipe.
                rest = &rest[1..];
                continue;
            }
            let mut words = rest.split_whitespace();
            if !matches!(words.next(), Some("grep" | "egrep" | "fgrep")) {
                continue;
            }
            for word in words {
                match word.strip_prefix('-') {
                    Some("-quiet" | "-silent") => return true,
                    Some(long) if long.starts_with('-') => {}
                    Some(letters) if letters.contains('q') => return true,
                    Some(_) => {}
                    None => break,
                }
            }
        }
        false
    }

    #[test]
    fn a_pipe_into_a_quiet_grep_is_known_in_each_of_its_spellings() {
        for quiet in [
            r#"printf '%s\n' "$values" | grep -q "^X""#,
            r#"echo "$listing" | grep -qiE '/boot(x64|aa64)\.efi$' || {"#,
            r#"if printf '%s\n' "$dyn" | grep -E -q 'RPATH'; then"#,
            r#"tool |grep -iq x"#,
            r#"tool | egrep --quiet x"#,
            r#"tool | fgrep --silent x && echo y"#,
            r#"a | sort | grep -qx b"#,
        ] {
            assert!(pipes_into_a_quiet_grep(quiet), "{quiet}");
        }
        for fine in [
            r#"grep -q "^X" <<< "$values""#,
            r#"tool | grep -c x"#,
            r#"tool | grep -E "^q" | sha256sum"#,
            r#"grep -q x file || grep -q y file"#,
            r#"tool | grep x -q"#,
        ] {
            assert!(!pipes_into_a_quiet_grep(fine), "{fine}");
        }
    }

    /// `clean_packages_with_changed_config` reads Buildroot's answer whole,
    /// whatever its length: with more of it than a pipe holds (64 KiB) after
    /// the line it looks for, a pipe into `grep -q` fails every time (the
    /// writer blocks on the full pipe and dies when grep ends), which the
    /// run then reports as a package Buildroot does not have. On a shorter
    /// answer the same pipe failed now and then, on a busy host.
    #[cfg(unix)]
    #[test]
    fn a_long_list_of_options_is_read_whole() {
        use std::process::Command;
        const SHELL: &str = r#"set -euo pipefail; BUILDROOT_DIR="$2"; source "$1"; clean_packages_with_changed_config "$2""#;
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let library = repo.join("scripts/lib/image-common.sh");
        let br = std::env::temp_dir().join(format!("embra-long-options-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&br);
        std::fs::create_dir_all(br.join("output/build")).unwrap();
        std::fs::write(br.join("Makefile"), "include opts.mk\nprintvars:\n\t@printf '%s\\n' $(foreach v,$(VARS),\"$(v)='$($(v))'\")\n%-dirclean:\n\t@true\n").unwrap();
        // 100,000 bytes of options on the second line, after Mesa's version.
        let long: String = (0..10_000).map(|n| format!(" -Do{n:04}=1")).collect();
        assert!(long.len() >= 100_000);
        let mut opts = format!("MESA3D_VERSION = 26.3.1\nMESA3D_CONF_OPTS ={long}\n");
        for var in ["HOST_MESA3D", "LLVM", "HOST_LLVM", "LIBDRM", "LIBGLVND"] {
            opts.push_str(&format!("{var}_VERSION = 1.0\n"));
        }
        std::fs::write(br.join("opts.mk"), opts).unwrap();
        for run in 0..3 {
            let out = Command::new("bash").arg("-c").arg(SHELL).arg("bash").arg(&library).arg(&br).output().unwrap();
            let said = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
            assert!(out.status.success(), "run {run}: {said}");
            assert!(!said.contains("names no version"), "run {run}: {said}");
        }
        for pkg in ["mesa3d", "host-mesa3d", "llvm", "host-llvm", "libdrm", "libglvnd"] {
            assert_eq!(std::fs::read_to_string(br.join(format!("output/build/.embraos-config-{pkg}"))).map(|s| s.trim().len()).unwrap_or(0), 64, "{pkg}'s stamp is a sha256");
        }
        let _ = std::fs::remove_dir_all(&br);
    }

    /// `assert_mesa_runtime` (scripts/lib/image-common.sh), run on a stand-in
    /// root filesystem of each architecture and Mesa's record of its options:
    /// the tree as the build makes it passes, with one list of drivers for
    /// both, and each missing or extra piece stops the image with its reason.
    #[cfg(unix)]
    #[test]
    fn the_image_check_wants_mesas_drivers_glvnd_and_no_opencl_compiler() {
        use std::process::Command;
        const SHELL: &str = r#"set -euo pipefail; BUILDROOT_DIR="$2"; source "$1"; assert_mesa_runtime "$3""#;
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let library = repo.join("scripts/lib/image-common.sh");
        let version = std::fs::read_to_string(repo.join("buildroot/override.mk")).unwrap().lines().find_map(|l| l.strip_prefix("override MESA3D_VERSION = ").map(|v| v.trim().to_string())).unwrap();
        let root = std::env::temp_dir().join(format!("embra-mesa-check-{}", std::process::id()));
        let (br, tgt) = (root.join("br"), root.join("target"));
        let write = |path: &Path, text: &str| {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        let options = |gallium: &[&str]| {
            let list = gallium.iter().map(|d| format!("\"{d}\"")).collect::<Vec<_>>().join(",");
            let o = format!(
                r#"[{{"name":"gallium-drivers","value":[{list}]}},{{"name":"vulkan-drivers","value":["intel","amd","virtio"]}},{{"name":"glvnd","value":"enabled"}},{{"name":"mesa-clc","value":"system"}},{{"name":"precomp-compiler","value":"system"}}]"#
            );
            write(&br.join(format!("output/build/mesa3d-{version}/buildroot-build/meson-info/intro-buildoptions.json")), &o);
        };
        let arch = std::cell::Cell::new("x86_64");
        let tree = || {
            let _ = std::fs::remove_dir_all(&root);
            write(&br.join(".config"), &format!("BR2_{}=y\n", arch.get()));
            options(&["llvmpipe", "virgl", "radeonsi", "iris", "svga"]);
            for lib in [format!("libgallium-{version}.so"), "libEGL.so.1".into(), "libEGL_mesa.so.0".into(), "libvulkan.so.1".into(), "libvulkan_radeon.so".into(), "libvulkan_intel.so".into()] {
                write(&tgt.join("usr/lib").join(lib), "");
            }
            // The Venus driver's library, with the words it names a device by.
            write(&tgt.join("usr/lib/libvulkan_virtio.so"), "\u{7f}ELF\0venus\0Virtio-GPU Venus (%s)\0");
            write(&tgt.join("usr/share/glvnd/egl_vendor.d/50_mesa.json"), r#"{"file_format_version":"1.0.0","ICD":{"library_path":"libEGL_mesa.so.0"}}"#);
            write(&tgt.join("usr/lib/gbm/dri_gbm.so"), "");
            for (icd, lib) in [("radeon", "libvulkan_radeon.so"), ("intel", "libvulkan_intel.so"), ("virtio", "libvulkan_virtio.so")] {
                write(&tgt.join(format!("usr/share/vulkan/icd.d/{icd}_icd.json")), &format!(r#"{{"ICD":{{"api_version":"1.4","library_path":"/usr/lib/{lib}"}},"file_format_version":"1.0.1"}}"#));
            }
        };
        let run = || {
            let out = Command::new("bash").arg("-c").arg(SHELL).arg("bash").arg(&library).arg(&br).arg(&tgt).output().unwrap();
            (out.status.success(), format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr)))
        };
        for built_for in ["x86_64", "aarch64"] {
            arch.set(built_for);
            tree();
            let (ok, said) = run();
            assert!(ok && said.contains(&format!("mesa: {version}, Gallium llvmpipe,virgl,radeonsi,iris,svga, Vulkan intel,amd,virtio,")), "{built_for}: {said}");
            // An aarch64 image is held to the Vulkan drivers and to every
            // Gallium driver as an x86_64 one is.
            std::fs::remove_file(tgt.join("usr/share/vulkan/icd.d/intel_icd.json")).unwrap();
            let (ok, said) = run();
            assert!(!ok && said.contains("no Vulkan manifest"), "{built_for}: {said}");
            tree();
            options(&["llvmpipe"]);
            let (ok, said) = run();
            assert!(!ok && said.contains("not built with the drivers"), "{built_for}: {said}");
        }
        arch.set("x86_64");

        let refused: [(&str, &dyn Fn()); 10] = [
            ("no Vulkan manifest", &|| std::fs::remove_file(tgt.join("usr/share/vulkan/icd.d/virtio_icd.json")).unwrap()),
            ("which is not in the rootfs", &|| std::fs::remove_file(tgt.join("usr/lib/libvulkan_virtio.so")).unwrap()),
            ("does not name its device 'Virtio-GPU Venus (", &|| write(&tgt.join("usr/lib/libvulkan_virtio.so"), "\u{7f}ELF\0venus\0Virtio-GPU (%s)\0")),
            ("not built with the drivers", &|| options(&["llvmpipe", "virgl", "radeonsi", "iris"])),
            ("no Vulkan manifest", &|| std::fs::remove_file(tgt.join("usr/share/vulkan/icd.d/radeon_icd.json")).unwrap()),
            ("which is not in the rootfs", &|| std::fs::remove_file(tgt.join("usr/lib/libvulkan_intel.so")).unwrap()),
            ("Gallium libraries", &|| write(&tgt.join("usr/lib/libgallium-25.3.0.so"), "")),
            ("the OpenCL compiler stays on the build host", &|| write(&tgt.join("usr/lib/libclang-cpp.so.21.1"), "")),
            ("glvnd's libEGL.so.1 or Mesa's vendor file", &|| std::fs::remove_file(tgt.join("usr/share/glvnd/egl_vendor.d/50_mesa.json")).unwrap()),
            ("no /usr/lib/gbm/dri_gbm.so", &|| std::fs::remove_file(tgt.join("usr/lib/gbm/dri_gbm.so")).unwrap()),
        ];
        for (reason, change) in refused {
            tree();
            change();
            let (ok, said) = run();
            assert!(!ok && said.contains(reason), "{reason}: {said}");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    /// `clean_package_with_changed_recipe` (scripts/lib/image-common.sh), on
    /// a stand-in Buildroot tree, for the shader compiler the model server's
    /// Vulkan backend is built with: a recipe the tree's stamp does not
    /// describe removes the host package's build directory and the model
    /// server's, which was built with it; the same recipe again removes
    /// nothing; and a package not built leaves what it would have built
    /// alone.
    #[cfg(unix)]
    #[test]
    fn a_changed_recipe_builds_its_host_package_and_what_was_built_with_it_again() {
        use std::process::Command;
        const SHELL: &str = r#"set -euo pipefail; BUILDROOT_DIR="$2"; source "$1"; clean_package_with_changed_recipe "$2" embra-shaderc embra-llama-cpp"#;
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let library = repo.join("scripts/lib/image-common.sh");
        let br = std::env::temp_dir().join(format!("embra-recipe-stamp-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&br);
        let build = br.join("output/build");
        let (host, target, server, stamp) = (
            build.join("host-embra-shaderc-2026.4"),
            build.join("embra-shaderc-2026.4"),
            build.join("embra-llama-cpp-1.1.0"),
            build.join(".embraos-recipe-embra-shaderc"),
        );
        let built = |dirs: &[&Path]| {
            for d in dirs {
                std::fs::create_dir_all(d).unwrap();
                std::fs::write(d.join(".stamp_built"), "").unwrap();
            }
        };
        let run = || {
            let out = Command::new("bash").arg("-c").arg(SHELL).arg("bash").arg(&library).arg(&br).output().unwrap();
            (out.status.success(), format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr)))
        };

        built(&[&host, &target, &server]);
        let (ok, said) = run();
        assert!(ok, "{said}");
        assert!(!host.exists() && !target.exists() && !server.exists(), "no stamp: each build directory of the package and the model server's removed ({said})");
        assert!(said.contains("host-embra-shaderc-2026.4 was built from; removed"), "{said}");
        assert!(said.contains("embra-llama-cpp-1.1.0 was built with the embra-shaderc removed above; removed, and embra-llama-cpp builds again after it"), "{said}");
        let sum = std::fs::read_to_string(&stamp).unwrap();
        assert_eq!(sum.trim().len(), 64, "the stamp is the recipe's sha256: {sum}");

        built(&[&host, &server]);
        let (ok, said) = run();
        assert!(ok && said.is_empty() && host.exists() && server.exists(), "the recipe the stamp describes: nothing removed ({said})");

        std::fs::remove_dir_all(&host).unwrap();
        std::fs::write(&stamp, "another recipe\n").unwrap();
        let (ok, said) = run();
        assert!(ok && said.is_empty() && server.exists(), "nothing of the package built: the model server's build is kept ({said})");
        assert_eq!(std::fs::read_to_string(&stamp).unwrap(), sum, "the stamp describes this recipe again");
        let _ = std::fs::remove_dir_all(&br);
    }

    /// `clean_modules_built_before_the_kernel` (scripts/lib/image-common.sh),
    /// on a stand-in Buildroot tree: NVIDIA's package builds again when the
    /// kernel builds in this run, when the kernel was built after it, and
    /// when a fragment is newer than the kernel's configuration; it is kept
    /// otherwise, and a package not built has nothing to clean.
    #[cfg(unix)]
    #[test]
    fn a_module_built_before_the_kernel_builds_again_after_it() {
        use std::process::Command;
        const SHELL: &str = r#"set -euo pipefail; BUILDROOT_DIR="$2"; source "$1"; clean_modules_built_before_the_kernel "$2" embra-nvidia "$3""#;
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let library = repo.join("scripts/lib/image-common.sh");
        let br = std::env::temp_dir().join(format!("embra-module-stamp-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&br);
        let (kernel, package, fragment) = (br.join("output/build/linux-6.18.60"), br.join("output/build/embra-nvidia-620.85.02"), br.join("linux.fragment"));
        // A file at a time of the test's day, set here: no program is
        // started for it (another test's lock is held by every child that
        // forks while it is taken, until the child's exec).
        let at = |path: &Path, when: &str| {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            let time: Vec<u64> = when.rsplit_once(' ').expect("a day and a time").1.split(':').map(|n| n.parse().unwrap()).collect();
            let minute = time[0] * 60 + time[1];
            let file = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(path).unwrap();
            file.set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_764_547_200 + minute * 60)).unwrap();
        };
        let tree = |kernel_built: Option<&str>, fragment_at: &str| {
            let _ = std::fs::remove_dir_all(&br);
            std::fs::create_dir_all(&br).unwrap();
            std::fs::write(br.join("Makefile"), "%-dirclean:\n\t@true\n").unwrap();
            at(&kernel.join(".config"), "2026-12-01 10:00:00");
            if let Some(when) = kernel_built {
                at(&kernel.join(".stamp_built"), when);
            }
            at(&package.join(".stamp_built"), "2026-12-01 12:00:00");
            at(&fragment, fragment_at);
        };
        let run = || {
            let out = Command::new("bash").arg("-c").arg(SHELL).arg("bash").arg(&library).arg(&br).arg(&fragment).env("LINUX_KERNEL_VERSION", "6.18.60").output().unwrap();
            (out.status.success(), format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr)))
        };

        tree(Some("2026-12-01 11:00:00"), "2026-12-01 09:00:00");
        let (ok, said) = run();
        assert!(ok && said.is_empty() && package.exists(), "built after the kernel, nothing newer: kept ({said})");

        for (kernel_built, fragment_at, why) in [
            (Some("2026-12-01 13:00:00"), "2026-12-01 09:00:00", "the kernel was built after it"),
            (Some("2026-12-01 11:00:00"), "2026-12-01 10:30:00", "is newer than the kernel's configuration"),
            (None, "2026-12-01 09:00:00", "the kernel builds in this run"),
        ] {
            tree(kernel_built, fragment_at);
            let (ok, said) = run();
            assert!(ok && said.contains("modules: embra-nvidia builds again after the kernel") && said.contains(why), "{why}: {said}");
            assert!(!package.exists(), "{why}: the package's build directory is removed");
        }

        tree(Some("2026-12-01 13:00:00"), "2026-12-01 09:00:00");
        std::fs::remove_dir_all(&package).unwrap();
        let (ok, said) = run();
        assert!(ok && said.is_empty(), "nothing built: nothing to clean ({said})");
        let _ = std::fs::remove_dir_all(&br);
    }

    /// Disk encryption in the image (stage C of the plan of 2026-12-05): both
    /// defconfigs build cryptsetup, and lvm2 for libdevmapper alone (its
    /// standard install off: no volume manager in the image).
    #[test]
    fn both_defconfigs_ask_for_cryptsetup_without_the_volume_manager() {
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        for defconfig in ["buildroot/configs/embraos_x86_64_defconfig", "buildroot/configs/embraos_aarch64_defconfig"] {
            let text = std::fs::read_to_string(repo.join(defconfig)).unwrap();
            let lines: Vec<&str> = text.lines().collect();
            assert!(lines.contains(&"BR2_PACKAGE_CRYPTSETUP=y"), "{defconfig}");
            assert!(lines.contains(&"# BR2_PACKAGE_LVM2_STANDARD_INSTALL is not set"), "{defconfig}: no volume manager");
            assert!(!lines.iter().any(|l| l.starts_with("BR2_PACKAGE_LVM2_STANDARD_INSTALL=")), "{defconfig}");
            for kept in ["BR2_PACKAGE_E2FSPROGS=y", "BR2_PACKAGE_E2FSPROGS_RESIZE2FS=y"] {
                assert!(lines.contains(&kept), "{defconfig}: {kept} (e2fsck, e2label, dumpe2fs and resize2fs convert and grow a volume)");
            }
        }
    }

    /// The x86_64 kernel has no sound: the OS plays none, and the HD Audio
    /// driver of the base configuration said at every boot that it found no
    /// codec. The aarch64 kernel keeps its base configuration's sound, which
    /// the Raspberry Pi's display driver (vc4) depends on: the line is the
    /// x86_64 fragment's and no other's.
    #[test]
    fn the_x86_64_kernel_has_no_sound_and_the_aarch64_kernel_keeps_what_vc4_needs() {
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let lines = |fragment: &str| -> Vec<String> {
            std::fs::read_to_string(repo.join("buildroot/board/embraos").join(fragment)).unwrap().lines().map(str::to_string).collect()
        };
        let off = "# CONFIG_SOUND is not set".to_string();
        assert!(lines("linux-x86_64.fragment").contains(&off), "the x86_64 fragment turns sound off");
        for fragment in ["linux.fragment", "linux-aarch64.fragment"] {
            assert!(!lines(fragment).iter().any(|l| l.contains("CONFIG_SOUND") || l.contains("CONFIG_SND")), "{fragment} leaves sound as the base configuration has it");
        }
    }

    /// The swarm's bus (experimental) joins a multicast group on every card,
    /// which needs the kernel's IGMP: `IP_MULTICAST`. Both base
    /// configurations set it today and nothing else held them to it. The
    /// shared fragment names it, built in, so the image's read-back of the
    /// fragments fails a kernel without it on either architecture. Over
    /// IPv6 the bus and the links need the kernel's IPv6, MLD and
    /// link-local addresses with it: `IPV6`, built in by the same fragment.
    #[test]
    fn the_shared_fragment_names_multicast_for_the_swarms_bus() {
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let lines = |fragment: &str| -> Vec<String> {
            std::fs::read_to_string(repo.join("buildroot/board/embraos").join(fragment)).unwrap().lines().map(str::to_string).collect()
        };
        for symbol in ["IP_MULTICAST", "IPV6"] {
            assert!(lines("linux.fragment").contains(&format!("CONFIG_{symbol}=y")), "the shared fragment builds {symbol} in");
            for fragment in ["linux.fragment", "linux-x86_64.fragment", "linux-aarch64.fragment"] {
                assert!(
                    !lines(fragment).iter().any(|l| *l == format!("CONFIG_{symbol}=m") || *l == format!("# CONFIG_{symbol} is not set")),
                    "{fragment} does not take {symbol} back"
                );
            }
        }
    }

    /// dm-crypt, XTS, AES and SHA-256 are built in on both architectures by
    /// the shared fragment, and each architecture's own AES by its own:
    /// never a module, since the image loads none for them (arm64's base
    /// configuration builds the device mapper and XTS as modules, which the
    /// fragment overrides). The kernel's user-space crypto API is not asked
    /// for: cryptsetup's crypto is OpenSSL's.
    #[test]
    fn the_fragments_build_dm_crypt_and_xts_in_on_both_architectures() {
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let lines = |fragment: &str| -> Vec<String> {
            std::fs::read_to_string(repo.join("buildroot/board/embraos").join(fragment)).unwrap().lines().map(str::to_string).collect()
        };
        let shared = lines("linux.fragment");
        for symbol in ["MD", "BLK_DEV_DM", "DM_CRYPT", "CRYPTO_XTS", "CRYPTO_AES", "CRYPTO_SHA256"] {
            assert!(shared.contains(&format!("CONFIG_{symbol}=y")), "the shared fragment builds {symbol} in");
            assert!(!shared.contains(&format!("CONFIG_{symbol}=m")), "{symbol} is no module");
        }
        for fragment in [&shared, &lines("linux-x86_64.fragment"), &lines("linux-aarch64.fragment")] {
            assert!(!fragment.iter().any(|l| l.starts_with("CONFIG_CRYPTO_USER_API")), "no fragment asks for AF_ALG");
        }
        let x86 = lines("linux-x86_64.fragment");
        assert!(x86.contains(&"CONFIG_CRYPTO_AES_NI_INTEL=y".to_string()));
        let arm = lines("linux-aarch64.fragment");
        for symbol in ["CRYPTO_AES_ARM64_CE_BLK", "CRYPTO_AES_ARM64_BS", "CRYPTO_AES_ARM64_NEON_BLK"] {
            assert!(arm.contains(&format!("CONFIG_{symbol}=y")), "the aarch64 fragment builds {symbol} in");
        }
        for (name, own) in [("x86_64", &x86), ("aarch64", &arm)] {
            assert!(!own.iter().any(|l| l.starts_with("CONFIG_DM_CRYPT=") || l.starts_with("CONFIG_CRYPTO_XTS=")), "{name}: the shared fragment is the one place");
        }
    }

    /// The image check holds the root filesystem to what disk encryption
    /// needs: cryptsetup and the e2fsprogs programs the encryption runs
    /// (e2fsck, resize2fs, e2label, dumpe2fs) there, no volume manager and
    /// no device-mapper udev rule (which post_build.sh removes), and a
    /// library that names the requirement an unfinished encryption leaves.
    #[test]
    fn the_image_check_wants_cryptsetup_the_filesystem_tools_and_no_volume_manager() {
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let script = std::fs::read_to_string(repo.join("scripts/lib/image-common.sh")).unwrap();
        let start = script.find("\nassert_disk_encryption_runtime() {").expect("the check");
        let body = &script[start..start + script[start..].find("\n}\n").expect("its end")];
        // Each line that looks, not a word of its messages.
        for needed in [
            "    for f in usr/sbin/cryptsetup sbin/e2fsck sbin/resize2fs sbin/e2label sbin/dumpe2fs; do\n        [ -x \"$tgt/$f\" ] \\\n",
            "    for f in \"$tgt/usr/sbin/lvm\" \"$tgt/sbin/lvm\"; do\n        [ ! -e \"$f\" ] || reject_image",
            "    for f in \"$tgt\"/lib/udev/rules.d/*-dm.rules \"$tgt\"/lib/udev/rules.d/*-dm-*.rules \"$tgt\"/usr/lib/udev/rules.d/*-dm.rules \"$tgt\"/usr/lib/udev/rules.d/*-dm-*.rules; do\n        [ ! -e \"$f\" ] || reject_image",
            "    for f in \"$tgt\"/usr/lib/libcryptsetup.so.*; do\n        [ -f \"$f\" ] && [ ! -L \"$f\" ] || continue\n",
            "    [ \"$n\" -eq 1 ] || reject_image",
            "    grep -aq 'online-reencrypt' \"$lib\" \\\n        || reject_image",
        ] {
            assert!(body.contains(needed), "the check has {needed:?}");
        }
        assert!(script.contains("\n    assert_disk_encryption_runtime \"$tgt\"\n"), "assert_rootfs_invariants calls it");
        let post_build = std::fs::read_to_string(repo.join("buildroot/board/embraos/post_build.sh")).unwrap();
        assert!(
            post_build.contains("for d in \"${TARGET_DIR}/lib/udev/rules.d\" \"${TARGET_DIR}/usr/lib/udev/rules.d\"; do\n    rm -f \"$d\"/*-dm.rules \"$d\"/*-dm-*.rules\ndone"),
            "post_build.sh removes the device mapper's rules from both of udev's directories"
        );
    }

    /// `partition_is_luks` (scripts/lib/disk-layout.sh), run by bash on a
    /// stand-in image whose partition table is a stand-in too: the LUKS
    /// magic at the partition's start says yes, ext4's first sector and an
    /// unknown name say no, and the image is not written. Both host scripts
    /// ask it before they mount or wipe a partition.
    #[test]
    fn a_host_script_refuses_an_encrypted_partition_and_changes_nothing() {
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let dir = std::env::temp_dir().join(format!("embra-boot-luks-script-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let image = dir.join("disk.img");
        let mut bytes = vec![0u8; 8 * 512];
        bytes[2 * 512..2 * 512 + 8].copy_from_slice(b"LUKS\xba\xbe\x00\x02");
        std::fs::write(&image, &bytes).unwrap();
        let script = format!(
            "set -euo pipefail\nsource '{}'\npartition_by_name() {{ case \"$2\" in state) echo '2 2' ;; data) echo '4 2' ;; esac; }}\nfor n in state data none; do if partition_is_luks \"$1\" \"$n\"; then echo \"$n yes\"; else echo \"$n no\"; fi; done\n",
            repo.join("scripts/lib/disk-layout.sh").display()
        );
        let out = std::process::Command::new("bash").arg("-c").arg(&script).arg("bash").arg(&image).output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        assert_eq!(String::from_utf8_lossy(&out.stdout), "state yes\ndata no\nnone no\n");
        assert_eq!(std::fs::read(&image).unwrap(), bytes, "nothing written");
        // The three functions themselves, run on the stand-in with their
        // writes stubbed: the encrypted partition ends in the refusal and
        // nothing is mounted or made; the plain one goes on to the mount.
        let image = dir.join("disk.img");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(&image, &bytes).unwrap();
        for (file, function, args) in [
            ("scripts/seed-state.sh", "mount_partition", "/mnt/x"),
            ("scripts/seed-state.sh", "wipe_partition", "STATE"),
            ("scripts/embraos-backup.sh", "mount_partition", "/mnt/x"),
        ] {
            let script = format!(
                "set -uo pipefail\nsource '{layout}'\npartition_by_name() {{ case \"$2\" in state) echo '2 2' ;; data) echo '4 2' ;; esac; }}\n\
                 eval \"$(sed -n '/^{function}() {{/,/^}}/p' '{file}')\"\n\
                 SUDO=''; IMAGE=\"$1\"\n\
                 die() {{ echo \"REFUSED $*\"; exit 1; }}; log_error() {{ echo \"REFUSED $*\"; }}; log_info() {{ :; }}\n\
                 mount() {{ echo WRITTEN; }}; mkfs.ext4() {{ echo WRITTEN; }}; mkdir() {{ :; }}\n\
                 get_partition_geometry() {{ PART_OFFSET=0; PART_SIZE=0; }}\n\
                 for n in state data; do ( {function} $n {args} ) && echo \"$n went on\"; done\n",
                layout = repo.join("scripts/lib/disk-layout.sh").display(),
                file = repo.join(file).display(),
            );
            let out = std::process::Command::new("bash").arg("-c").arg(&script).arg("bash").arg(&image).output().unwrap();
            let said = String::from_utf8_lossy(&out.stdout);
            let first = said.lines().next().unwrap_or("");
            assert!(first.starts_with("REFUSED ") && first.contains("'state' is encrypted (LUKS2)") && first.contains("nothing was changed"), "{file} {function}: {said}");
            assert_eq!(said.matches("WRITTEN").count(), 1, "{file} {function}: the plain one alone is written: {said}");
            assert!(said.ends_with("data went on\n"), "{file} {function}: the plain one is not refused: {said}");
        }
        assert_eq!(std::fs::read(&image).unwrap(), bytes, "nothing written");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The host's backup script keeps nothing of a backup that was refused
    /// (an encrypted partition, a mount that failed): a backup's directory
    /// is made once both partitions are mounted. A backup is complete once
    /// it holds `backup.json`, the last file a backup writes, and a restore
    /// takes no other: without a name the newest complete one, and a named
    /// one that is not complete is refused before anything is asked or
    /// mounted. The script's backup and restore sections are run by bash
    /// with their checks and their mounts stubbed.
    #[test]
    fn the_hosts_backup_script_keeps_nothing_of_a_refused_backup_and_restores_no_unfinished_one() {
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let file = repo.join("scripts/embraos-backup.sh");
        let dir = std::env::temp_dir().join(format!("embra-boot-backup-script-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let backups = dir.join("backups");
        // An older backup that finished, and a newer directory that a backup which did not finish left.
        for (name, complete) in [("2026-01-01_000000", true), ("2026-01-02_000000", false)] {
            std::fs::create_dir_all(backups.join(name).join("state")).unwrap();
            std::fs::create_dir_all(backups.join(name).join("data")).unwrap();
            if complete {
                std::fs::write(backups.join(name).join("backup.json"), "{}").unwrap();
            }
        }
        let run = |body: &str| {
            let script = format!(
                "set -uo pipefail\n\
                 eval \"$(sed -n -e '/^STATE_NEXT_BOOT=/p' -e '/^# --- Backup ---/,/^# --- List ---/p' '{file}')\"\n\
                 BACKUP_DIR=\"$1\"; IMAGE=/nowhere/embraos.img; STATE_PART=state; DATA_PART=data; YELLOW=''; NC=''\n\
                 check_root() {{ :; }}; check_image() {{ :; }}; check_no_vm_using_image() {{ :; }}; do_list() {{ :; }}; die() {{ log_error \"$*\"; exit 1; }}\n\
                 make_mount_points() {{ MOUNT_STATE=\"$BACKUP_DIR/../mount-point\"; MOUNT_DATA=\"$MOUNT_STATE\"; }}\n\
                 log_info() {{ :; }}; log_warn() {{ echo \"WARNED $*\"; }}; log_error() {{ echo \"REFUSED $*\"; }}\n\
                 log_step() {{ echo \"STEP $*\"; case \"$*\" in 'Restoring from:'*) exit 0 ;; esac; }}\n\
                 mount_partition() {{ echo 'REFUSED the mount'; exit 1; }}\n\
                 {body}\n",
                file = file.display(),
            );
            let out = std::process::Command::new("bash").arg("-c").arg(&script).arg("bash").arg(&backups).stdin(std::process::Stdio::null()).output().unwrap();
            (out.status.success(), format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr)))
        };
        let held = || {
            let mut names: Vec<String> = std::fs::read_dir(&backups).unwrap().map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned()).collect();
            names.sort();
            names
        };
        // A backup whose mount is refused leaves no directory behind.
        let (ok, said) = run("( do_backup refused )");
        assert!(!ok && said.contains("REFUSED the mount"), "{said}");
        assert_eq!(held(), ["2026-01-01_000000", "2026-01-02_000000"], "a refused backup leaves nothing: {said}");
        // Nor does one of a machine whose restore did not finish: the marker
        // on STATE says so (`next_boot`).
        let begun = crate::next_boot::Scheduled::BegunRestore { name: "2026-01-03_000000".into() }.text().replace('\n', "\\n");
        let (ok, said) = run(&format!("mount_partition() {{ mkdir -p \"$2\"; printf '{begun}' > \"$2/{}\"; }}\n( do_backup half )", crate::next_boot::MARKER_NAME));
        assert!(!ok && said.contains("REFUSED A restore did not finish in this image"), "{said}");
        assert_eq!(held(), ["2026-01-01_000000", "2026-01-02_000000"], "{said}");
        // And one whose marker cannot be read, which the boot halts at too.
        let (ok, said) = run(&format!("mount_partition() {{ mkdir -p \"$2\"; printf 'mode=restore\\nname=\\377\\nbegun=1\\n' > \"$2/{}\"; }}\n( do_backup torn )", crate::next_boot::MARKER_NAME));
        assert!(!ok && said.contains("REFUSED The marker of the next boot on STATE (next-boot) cannot be read"), "{said}");
        assert_eq!(held(), ["2026-01-01_000000", "2026-01-02_000000"], "{said}");
        // Without a name a restore takes the newest backup that finished.
        let (ok, said) = run("( do_restore '' )");
        assert!(ok && said.contains("STEP Restoring from: 2026-01-01_000000"), "{said}");
        assert!(said.contains("WARNED Passed over, not complete (no backup.json): 2026-01-02_000000\n"), "the newer directory that was passed over is said: {said}");
        // A named one that did not finish is refused before anything is asked.
        let (ok, said) = run("( do_restore 2026-01-02_000000 )");
        assert!(!ok && said.contains("REFUSED") && said.contains("2026-01-02_000000") && said.contains("backup.json"), "{said}");
        assert!(!said.contains("STEP Restoring from"), "{said}");
        // None that finished: none is taken.
        std::fs::remove_file(backups.join("2026-01-01_000000/backup.json")).unwrap();
        let (ok, said) = run("( do_restore '' )");
        assert!(!ok && said.contains("REFUSED No complete backup"), "{said}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A job that waits for the next boot is of the machine it was given to,
    /// at the moment it was given: the host's backup copies none, and a
    /// restore neither brings one from a backup of before this rule nor
    /// leaves the one that stood on the image, where the next boot would run
    /// it over what was just brought back. The script knows the marker by the
    /// name the OS gives it.
    #[test]
    fn a_job_for_the_next_boot_is_in_no_backup_of_the_host_and_survives_no_restore() {
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let file = repo.join("scripts/embraos-backup.sh");
        let dir = std::env::temp_dir().join(format!("embra-boot-next-boot-script-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let marker = crate::next_boot::MARKER_NAME;
        let job = |name: &str| crate::next_boot::Scheduled::Restore { name: name.into() }.text();
        for at in ["machine/deeper", "backup", "old", "image"] {
            std::fs::create_dir_all(dir.join(at)).unwrap();
        }
        std::fs::write(dir.join("machine").join(marker), job("2026-01-01_000000")).unwrap();
        std::fs::write(dir.join("machine/deeper").join(marker), "a file of another's").unwrap();
        std::fs::write(dir.join("machine/soul.sha256"), "hash").unwrap();
        std::fs::write(dir.join("old").join(marker), job("2026-01-02_000000")).unwrap();
        std::fs::write(dir.join("old/soul.sha256"), "hash").unwrap();
        std::fs::write(dir.join("image").join(marker), job("2026-01-03_000000")).unwrap();
        let script = format!(
            "set -euo pipefail\neval \"$(sed -n '/^STATE_MACHINE_OWN=/,/^# --- What of DATA/p' '{}')\"\ncd \"$1\"\ncopy_state_out machine backup\nclear_state image\ncopy_state_in old image\n",
            file.display()
        );
        let out = std::process::Command::new("bash").arg("-c").arg(&script).arg("bash").arg(&dir).output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        let held = |at: &str| dir.join(at).join(marker).exists();
        assert!(!held("backup"), "a backup holds no job");
        assert!(dir.join("backup/soul.sha256").exists() && held("backup/deeper"), "it holds the rest, a file of that name deeper on STATE among it");
        assert!(!held("image"), "a restore leaves no job, the image's nor the backup's");
        assert!(dir.join("image/soul.sha256").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The tree carries one patch on cryptsetup: the data an encryption in
    /// place moves is synced before the header is written where it came
    /// from (a drive's volatile cache would otherwise hold the only copy).
    #[test]
    fn the_cryptsetup_patch_syncs_the_moved_data_before_the_header() {
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let dir = repo.join("buildroot/patches/cryptsetup");
        let mut names: Vec<String> = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        names.sort();
        assert_eq!(names, ["0001-luks2-the-data-an-encryption-moves-is-synced-before-its-header-is-placed.patch"]);
        let patch = std::fs::read_to_string(dir.join(&names[0])).unwrap();
        assert!(patch.starts_with("From: ") && patch.contains("\nSubject: [PATCH] ") && patch.contains("\nUpstream: ") && patch.contains("\n---\n--- a/lib/luks2/luks2_reencrypt.c\n+++ b/lib/luks2/luks2_reencrypt.c\n"), "the series' form");
        assert!(patch.contains("\n+\tif (fsync(devfd) < 0) {\n"), "the moved data is synced");
        assert!(!patch.contains("\ndiff --git") && !patch.contains("\nindex "), "no git lines in the diff");
    }

    /// The GPU modules embrad starts from (`EMBRAOS_GPU_ENTRIES`,
    /// buildroot/board/embraos/gpu.sh) are each a module by a line of a
    /// kernel fragment, or NVIDIA's by its recipe, and each has its directory
    /// of the module tree among the ones the build reads. A fragment makes a
    /// module of no other graphics driver: nothing would load it. What the
    /// image check holds each architecture's list to is what those lines
    /// build there, and the compatibility page has a row for each driver.
    /// Hyper-V's PCI bus, on which a card assigned to a virtual machine
    /// arrives, is built in on both.
    #[test]
    fn the_gpu_modules_are_modules_by_a_fragment_or_a_recipe() {
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let read = |p: &str| std::fs::read_to_string(repo.join(p)).unwrap_or_else(|e| panic!("{p}: {e}"));
        let script = read("buildroot/board/embraos/gpu.sh");
        let list = |name: &str| -> Vec<String> {
            let line = script.lines().find_map(|l| l.strip_prefix(&format!("{name}=\""))).unwrap_or_else(|| panic!("gpu.sh sets {name}"));
            line.trim_end_matches('"').split_whitespace().map(str::to_string).collect()
        };
        let (entries, roots) = (list("EMBRAOS_GPU_ENTRIES"), list("EMBRAOS_GPU_ROOTS"));
        assert_eq!(entries, ["xe", "amdgpu", "vmwgfx", "nvidia"]);
        // A driver, its kernel option and its directory in a module tree.
        const KERNEL: &[(&str, &str, &str)] = &[
            ("xe", "CONFIG_DRM_XE", "kernel/drivers/gpu/drm/xe/"),
            ("amdgpu", "CONFIG_DRM_AMDGPU", "kernel/drivers/gpu/drm/amd/amdgpu/"),
            ("vmwgfx", "CONFIG_DRM_VMWGFX", "kernel/drivers/gpu/drm/vmwgfx/"),
        ];
        let symbols = |fragment: &str| -> Vec<(String, String)> {
            read(&format!("buildroot/board/embraos/{fragment}")).lines().filter_map(|l| l.strip_prefix("CONFIG_")).filter_map(|l| l.split_once('=')).map(|(k, v)| (format!("CONFIG_{k}"), v.to_string())).collect()
        };
        let shared = symbols("linux.fragment");
        assert!(shared.contains(&("CONFIG_PCI_HYPERV".to_string(), "y".to_string())), "the shared fragment builds Hyper-V's PCI bus in");
        let script_check = read("scripts/lib/image-common.sh");
        for (arch, own) in [("x86_64", "linux-x86_64.fragment"), ("aarch64", "linux-aarch64.fragment")] {
            let merged: Vec<(String, String)> = shared.iter().cloned().chain(symbols(own)).collect();
            let value = |symbol: &str| -> Option<&str> { merged.iter().rev().find(|(k, _)| k == symbol).map(|(_, v)| v.as_str()) };
            let mut modules: Vec<&str> = Vec::new();
            for (driver, symbol, root) in KERNEL {
                assert!(entries.iter().any(|e| e == driver), "{driver} is on embrad's list");
                assert!(roots.iter().any(|r| r == root), "{driver}'s directory {root} is among the ones the build reads");
                match value(symbol) {
                    Some("m") => modules.push(driver),
                    Some("y") => {}
                    other => panic!("{symbol} on {arch}: {other:?}; a driver on embrad's list is a module or built in by a fragment line"),
                }
            }
            // No fragment makes a module of another graphics driver.
            for (symbol, kind) in &merged {
                if symbol.starts_with("CONFIG_DRM_") && kind == "m" {
                    assert!(KERNEL.iter().any(|(_, s, _)| s == symbol), "{symbol}=m on {arch}: nothing loads that module (gpu.sh's list)");
                }
            }
            if read(&format!("buildroot/configs/embraos_{arch}_defconfig")).lines().any(|l| l == "BR2_PACKAGE_EMBRA_NVIDIA=y") {
                assert!(entries.iter().any(|e| e == "nvidia") && roots.iter().any(|r| r == "extra/nvidia/"), "NVIDIA's modules are on the list, with their directory");
                modules.push("nvidia");
            }
            modules.sort_unstable();
            let held = format!("arch={arch} want=\"{} \"", modules.join(" "));
            assert!(script_check.contains(&held), "assert_gpu_modules holds {arch} to {modules:?} ({held})");
        }
        // xe and vmwgfx are modules on both architectures, by the shared fragment.
        for symbol in ["CONFIG_DRM_XE", "CONFIG_DRM_VMWGFX"] {
            assert!(shared.contains(&(symbol.to_string(), "m".to_string())), "{symbol}=m in the shared fragment");
        }
        // The compatibility page has a row for each driver on the list.
        let page = read("docs/VALIDATION-STATUS.md");
        for driver in &entries {
            assert!(page.lines().any(|l| l.starts_with('|') && l.contains(&format!("| `{driver}`"))), "docs/VALIDATION-STATUS.md has no row for `{driver}`");
        }
    }

    /// `assert_gpu_modules` (scripts/lib/image-common.sh), run on a stand-in
    /// root filesystem: the tree of each architecture as the build makes it
    /// passes (xe, vmwgfx and NVIDIA's on both; on aarch64 amdgpu as well,
    /// and the one library more that NVIDIA's EGL loads there), and each
    /// missing or wrong piece stops the image with its reason.
    #[cfg(unix)]
    #[test]
    fn the_image_check_wants_the_gpu_modules_for_this_kernel_and_nvidias_files() {
        use std::process::Command;
        const SHELL: &str = r#"set -euo pipefail; BUILDROOT_DIR="$2"; source "$1"; assert_gpu_modules "$3""#;
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let library = repo.join("scripts/lib/image-common.sh");
        let recipe = std::fs::read_to_string(repo.join("buildroot/package/embra-nvidia/embra-nvidia.mk")).unwrap();
        let v = recipe.lines().find_map(|l| l.strip_prefix("EMBRA_NVIDIA_VERSION = ")).expect("the recipe's version line").trim().to_string();
        let root = std::env::temp_dir().join(format!("embra-gpu-check-{}", std::process::id()));
        let (br, tgt) = (root.join("br"), root.join("target"));
        let write = |path: &Path, text: &str| {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        // A file at a time of the test's day, set here: no program is
        // started for it (another test's lock is held by every child that
        // forks while it is taken, until the child's exec).
        let at = |path: &Path, when: &str| {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            let time: Vec<u64> = when.rsplit_once(' ').expect("a day and a time").1.split(':').map(|n| n.parse().unwrap()).collect();
            let minute = time[0] * 60 + time[1];
            let file = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(path).unwrap();
            file.set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_764_547_200 + minute * 60)).unwrap();
        };
        let modules = tgt.join("lib/modules/6.18.60");
        let module = |path: &str, modinfo: &str| write(&modules.join(path), &format!("\u{7f}ELF\0{}\0", modinfo.replace('|', "\0")));
        let firmware = ["gsp_ga10x.bin", "gsp_tu10x.bin", "ucodes_ga10x.bin", "ucodes_tu10x.bin"];
        let tree = |arch: &str| {
            let _ = std::fs::remove_dir_all(&root);
            write(&br.join(".config"), &format!("BR2_{arch}=y\n"));
            let magic = "vermagic=6.18.60 SMP preempt mod_unload";
            module("kernel/drivers/gpu/drm/xe/xe.ko", magic);
            module("kernel/drivers/gpu/drm/vmwgfx/vmwgfx.ko", magic);
            if arch == "aarch64" {
                write(
                    &tgt.join("usr/share/embra/gpu.alias"),
                    "alias pci:v00008086d0000E20Bsv*sd*bc03sc*i* xe\nalias pci:v000015ADd00000406sv*sd*bc*sc*i* vmwgfx\nalias pci:v00001002d00007480sv*sd*bc*sc*i* amdgpu\nalias pci:v000010DEd*sv*sd*bc03sc00i00* nvidia\n",
                );
                module("kernel/drivers/gpu/drm/amd/amdgpu/amdgpu.ko", magic);
                write(&tgt.join(format!("usr/lib/libnvidia-rmapi-tegra.so.{v}")), "");
            } else {
                write(
                    &tgt.join("usr/share/embra/gpu.alias"),
                    "alias pci:v00008086d000064A0sv*sd*bc03sc*i* xe\nalias pci:v000015ADd00000405sv*sd*bc*sc*i* vmwgfx\nalias pci:v000010DEd*sv*sd*bc03sc00i00* nvidia\n",
                );
            }
            let fw: Vec<String> = firmware.iter().map(|f| format!("firmware=nvidia/{v}/{f}")).collect();
            module("extra/nvidia/nvidia.ko", &format!("{magic}|version={v}|{}", fw.join("|")));
            for m in ["nvidia-modeset", "nvidia-drm", "nvidia-uvm"] {
                module(&format!("extra/nvidia/{m}.ko"), &format!("{magic}|version={v}"));
            }
            for f in firmware {
                write(&tgt.join(format!("lib/firmware/nvidia/{v}/{f}")), "fw");
            }
            for lib in ["libcuda.so.1", "libnvidia-ptxjitcompiler.so.1", "libnvidia-ml.so.1", "libEGL_nvidia.so.0", "libGLESv2_nvidia.so.2", "libnvidia-allocator.so.1", "libnvidia-egl-gbm.so.1", "libnvidia-egl-wayland.so.1", "libnvidia-egl-wayland2.so.1"]
                .iter()
                .map(|l| l.to_string())
                .chain(["libnvidia-gpucomp", "libnvidia-eglcore", "libnvidia-glsi", "libnvidia-glvkspirv"].iter().map(|l| format!("{l}.so.{v}")))
            {
                write(&tgt.join("usr/lib").join(lib), "");
            }
            for (json, lib) in [("glvnd/egl_vendor.d/10_nvidia.json", "libEGL_nvidia.so.0"), ("egl/egl_external_platform.d/15_nvidia_gbm.json", "libnvidia-egl-gbm.so.1"), ("egl/egl_external_platform.d/10_nvidia_wayland.json", "libnvidia-egl-wayland.so.1"), ("egl/egl_external_platform.d/09_nvidia_wayland2.json", "libnvidia-egl-wayland2.so.1")] {
                write(&tgt.join("usr/share").join(json), &format!(r#"{{"file_format_version":"1.0.0","ICD":{{"library_path":"{lib}"}}}}"#));
            }
            write(&tgt.join("usr/lib/gbm/nvidia-drm_gbm.so"), "");
            write(&tgt.join("usr/bin/nvidia-smi"), "");
            std::fs::set_permissions(tgt.join("usr/bin/nvidia-smi"), std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
            write(&br.join(format!("output/build/embra-nvidia-{v}/LICENSE")), "NVIDIA Driver License Agreement\n");
            write(&tgt.join("usr/share/licenses/nvidia/LICENSE"), "NVIDIA Driver License Agreement\n");
            at(&br.join("output/build/linux-6.18.60/.stamp_built"), "2026-12-01 11:00:00");
            at(&br.join(format!("output/build/embra-nvidia-{v}/.stamp_built")), "2026-12-01 12:00:00");
        };
        let run = || {
            let out = Command::new("bash").current_dir(&repo).arg("-c").arg(SHELL).arg("bash").arg(&library).arg(&br).arg(&tgt).env("LINUX_KERNEL_VERSION", "6.18.60").output().unwrap();
            (out.status.success(), format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr)))
        };
        tree("x86_64");
        let (ok, said) = run();
        assert!(ok && said.contains(&format!("GPU modules: xe, vmwgfx and NVIDIA's {v}")) && said.contains("4 firmware files"), "{said}");

        let refused: [(&str, &dyn Fn()); 11] = [
            (
                "names iwlwifi nvidia vmwgfx xe, not nvidia vmwgfx xe alone, the GPU modules of x86_64",
                &|| {
                    write(
                        &tgt.join("usr/share/embra/gpu.alias"),
                        "alias pci:v00008086d000064A0sv*sd*bc03sc*i* xe\nalias pci:v00008086d00002723sv*sd*bc*sc*i* iwlwifi\nalias pci:v000015ADd00000405sv*sd*bc*sc*i* vmwgfx\nalias pci:v000010DEd*sv*sd*bc03sc00i00* nvidia\n",
                    )
                },
            ),
            // A module the kernel builds in on this architecture has no place on its list.
            (
                "names amdgpu nvidia vmwgfx xe, not nvidia vmwgfx xe alone",
                &|| {
                    write(
                        &tgt.join("usr/share/embra/gpu.alias"),
                        "alias pci:v00008086d000064A0sv*sd*bc03sc*i* xe\nalias pci:v00001002d00007480sv*sd*bc*sc*i* amdgpu\nalias pci:v000015ADd00000405sv*sd*bc*sc*i* vmwgfx\nalias pci:v000010DEd*sv*sd*bc03sc00i00* nvidia\n",
                    )
                },
            ),
            ("names nvidia xe, not nvidia vmwgfx xe alone", &|| write(&tgt.join("usr/share/embra/gpu.alias"), "alias pci:v00008086d000064A0sv*sd*bc03sc*i* xe\nalias pci:v000010DEd*sv*sd*bc03sc00i00* nvidia\n")),
            ("kernel/drivers/gpu/drm/vmwgfx/vmwgfx.ko is not in the rootfs", &|| std::fs::remove_file(modules.join("kernel/drivers/gpu/drm/vmwgfx/vmwgfx.ko")).unwrap()),
            ("is built for '6.18.59", &|| module("kernel/drivers/gpu/drm/xe/xe.ko", "vermagic=6.18.59 SMP preempt mod_unload")),
            ("(the recipe's version)", &|| module("extra/nvidia/nvidia-drm.ko", "vermagic=6.18.60 SMP preempt mod_unload|version=600.1.2")),
            ("built before this kernel", &|| at(&br.join("output/build/linux-6.18.60/.stamp_built"), "2026-12-01 13:00:00")),
            ("which is not in the rootfs (package/embra-nvidia, EMBRA_NVIDIA_FIRMWARE)", &|| std::fs::remove_file(tgt.join(format!("lib/firmware/nvidia/{v}/ucodes_tu10x.bin"))).unwrap()),
            ("/usr/lib/libcuda.so.1 is not in the rootfs", &|| std::fs::remove_file(tgt.join("usr/lib/libcuda.so.1")).unwrap()),
            ("names 'libnvidia-egl-gbm.so.9'", &|| write(&tgt.join("usr/share/egl/egl_external_platform.d/15_nvidia_gbm.json"), r#"{"ICD":{"library_path":"libnvidia-egl-gbm.so.9"}}"#)),
            ("is not the licence inside NVIDIA's installer", &|| write(&tgt.join("usr/share/licenses/nvidia/LICENSE"), "another text\n")),
        ];
        for (reason, change) in refused {
            tree("x86_64");
            change();
            let (ok, said) = run();
            assert!(!ok && said.contains(reason), "{reason}: {said}");
        }

        let rmapi_missing = format!("/usr/lib/libnvidia-rmapi-tegra.so.{v} is not in the rootfs");
        // (The x86_64 tree above passed without that library: it is the aarch64 driver's alone.)
        tree("aarch64");
        let (ok, said) = run();
        assert!(ok && said.contains(&format!("GPU modules: xe, vmwgfx, amdgpu and NVIDIA's {v}")) && said.contains("4 firmware files"), "{said}");
        let refused: [(&str, &dyn Fn()); 8] = [
            ("names no module, not amdgpu nvidia vmwgfx xe alone, the GPU modules of aarch64", &|| write(&tgt.join("usr/share/embra/gpu.alias"), "")),
            (
                "names amdgpu vmwgfx xe, not amdgpu nvidia vmwgfx xe alone",
                &|| {
                    let list = tgt.join("usr/share/embra/gpu.alias");
                    let without: String = std::fs::read_to_string(&list).unwrap().lines().filter(|l| !l.ends_with(" nvidia")).map(|l| format!("{l}\n")).collect();
                    write(&list, &without)
                },
            ),
            (
                "names nvidia vmwgfx xe, not amdgpu nvidia vmwgfx xe alone",
                &|| {
                    let list = tgt.join("usr/share/embra/gpu.alias");
                    let without: String = std::fs::read_to_string(&list).unwrap().lines().filter(|l| !l.ends_with(" amdgpu")).map(|l| format!("{l}\n")).collect();
                    write(&list, &without)
                },
            ),
            ("kernel/drivers/gpu/drm/amd/amdgpu/amdgpu.ko is not in the rootfs", &|| std::fs::remove_file(modules.join("kernel/drivers/gpu/drm/amd/amdgpu/amdgpu.ko")).unwrap()),
            ("amdgpu.ko is built for '6.18.59", &|| module("kernel/drivers/gpu/drm/amd/amdgpu/amdgpu.ko", "vermagic=6.18.59 SMP preempt mod_unload aarch64")),
            // The one library more that NVIDIA's EGL loads on aarch64.
            (&rmapi_missing, &|| std::fs::remove_file(tgt.join(format!("usr/lib/libnvidia-rmapi-tegra.so.{v}"))).unwrap()),
            ("extra/nvidia/nvidia-uvm.ko is not in the rootfs", &|| std::fs::remove_file(modules.join("extra/nvidia/nvidia-uvm.ko")).unwrap()),
            ("is not the licence inside NVIDIA's installer", &|| write(&tgt.join("usr/share/licenses/nvidia/LICENSE"), "another text\n")),
        ];
        for (reason, change) in refused {
            tree("aarch64");
            change();
            let (ok, said) = run();
            assert!(!ok && said.contains(reason), "{reason}: {said}");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The two launchers, each run with stand-ins on `PATH` for QEMU (which
    /// writes its arguments down, and answers `-device help` from a file) and
    /// for `uname`: headless there is no display card; `EMBRA_VNC=1` gives
    /// the VM its display card and the VNC server; `EMBRA_VGPU=gl` gives it
    /// the card that draws through the host's GPU, with QEMU's GL and no
    /// window, on a Linux host whose QEMU has that card, and is refused with
    /// its reason elsewhere and before QEMU is started. The aarch64 launcher
    /// takes KVM on an aarch64 host alone, gives its display a keyboard and
    /// a pointer, and passes the display console's knobs on.
    #[cfg(unix)]
    #[test]
    fn the_launchers_give_the_vm_a_display_card_and_one_that_draws_through_the_hosts_gpu() {
        use std::os::unix::fs::PermissionsExt;
        use std::process::Command;
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let root = std::env::temp_dir().join(format!("embra-launchers-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let bin = root.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let script = |name: &str, text: &str| {
            std::fs::write(bin.join(name), text).unwrap();
            std::fs::set_permissions(bin.join(name), std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        const QEMU: &str = "#!/bin/sh\nif [ \"$1\" = -device ] && [ \"$2\" = help ]; then cat \"$STANDIN_DEVICES\"; exit 0; fi\nfor a in \"$@\"; do printf '%s\\n' \"$a\"; done > \"$STANDIN_ARGS\"\n";
        script("qemu-system-x86_64", QEMU);
        script("qemu-system-aarch64", QEMU);
        script("uname", "#!/bin/sh\nif [ \"${1:-}\" = -m ]; then echo \"$STANDIN_MACHINE\"; else echo \"$STANDIN_SYSTEM\"; fi\n");
        for file in ["disk.img", "code.fd", "vars.fd", "plain-file"] {
            std::fs::write(root.join(file), b"stand-in").unwrap();
        }
        let with_gl = root.join("devices-with-gl");
        let without_gl = root.join("devices-without-gl");
        std::fs::write(&with_gl, "Display devices:\nname \"virtio-gpu-gl-pci\", bus PCI, alias \"virtio-gpu-gl\"\nname \"virtio-gpu-pci\", bus PCI, alias \"virtio-gpu\"\nname \"virtio-vga\", bus PCI\nname \"virtio-vga-gl\", bus PCI\n").unwrap();
        std::fs::write(&without_gl, "Display devices:\nname \"virtio-gpu-pci\", bus PCI, alias \"virtio-gpu\"\nname \"virtio-vga\", bus PCI\n").unwrap();
        let args_file = root.join("qemu.args");
        let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap_or_default());
        // One run: the launcher, the host's system and machine, QEMU's devices, the knobs. What it said, and QEMU's arguments if QEMU was started.
        let run = |launcher: &str, system: &str, machine: &str, devices: &Path, knobs: &[(&str, &str)]| -> (Option<i32>, String, Option<Vec<String>>) {
            let _ = std::fs::remove_file(&args_file);
            let mut command = Command::new("bash");
            command
                .current_dir(&root)
                .arg(repo.join("scripts").join(launcher))
                .arg(root.join("disk.img"))
                .stdin(std::process::Stdio::null())
                .env_clear()
                .env("PATH", &path)
                .env("TMPDIR", &root)
                .env("EMBRA_FW_CODE", root.join("code.fd"))
                .env("EMBRA_FW_VARS", root.join("vars.fd"))
                .env("STANDIN_ARGS", &args_file)
                .env("STANDIN_DEVICES", devices)
                .env("STANDIN_SYSTEM", system)
                .env("STANDIN_MACHINE", machine);
            for (key, value) in knobs {
                command.env(key, value);
            }
            let out = command.output().expect("bash runs the launcher");
            let said = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
            let args = std::fs::read_to_string(&args_file).ok().map(|text| text.lines().map(str::to_string).collect());
            (out.status.code(), said, args)
        };
        let has = |args: &[String], word: &str| args.iter().any(|a| a == word);
        // An option and its value, two arguments one after the other.
        let pair = |args: &[String], option: &str, value: &str| args.windows(2).any(|w| w[0] == option && w[1] == value);
        let kvm_usable = {
            let kvm = std::ffi::CString::new("/dev/kvm").unwrap();
            // SAFETY: a NUL-terminated path that lives across the call.
            unsafe { libc::access(kvm.as_ptr(), libc::R_OK | libc::W_OK) == 0 }
        };

        for (launcher, machine, plain_card, gl_card) in
            [("run-qemu.sh", "x86_64", "std", "virtio-vga-gl"), ("run-qemu-aarch64.sh", "aarch64", "virtio-gpu-pci", "virtio-gpu-gl-pci")]
        {
            let arm = launcher == "run-qemu-aarch64.sh";
            // Headless: no display card.
            let (code, said, args) = run(launcher, "Linux", machine, &with_gl, &[]);
            let args = args.unwrap_or_else(|| panic!("{launcher}: QEMU was started ({code:?}): {said}"));
            assert!(has(&args, "-nographic"), "{launcher}: {args:?}");
            assert!(!args.iter().any(|a| a.starts_with("virtio-gpu") || a.starts_with("virtio-vga") || a == "-vnc"), "{launcher}: {args:?}");
            if arm {
                assert_eq!(pair(&args, "-accel", "kvm"), kvm_usable, "{launcher}: KVM on an aarch64 host where /dev/kvm is this user's: {args:?}");
            }

            // EMBRA_VNC=1: the plain display card, the VNC server, and on the virt machine a keyboard and a pointer.
            let (_, said, args) = run(launcher, "Linux", machine, &with_gl, &[("EMBRA_VNC", "1")]);
            let args = args.unwrap_or_else(|| panic!("{launcher}: {said}"));
            assert!(pair(&args, "-display", "none") && pair(&args, "-vnc", "127.0.0.1:0,password-secret=vncpw") && !has(&args, "-nographic"), "{launcher}: {args:?}");
            if arm {
                assert!(pair(&args, "-device", plain_card), "{launcher}: {args:?}");
                assert!(pair(&args, "-device", "usb-kbd,bus=xhci-display.0") && pair(&args, "-device", "usb-tablet,bus=xhci-display.0"), "{launcher}: {args:?}");
            } else {
                assert!(pair(&args, "-vga", plain_card), "{launcher}: {args:?}");
            }
            assert!(!has(&args, gl_card), "{launcher}: {args:?}");
            assert!(said.contains("Display: VNC at 127.0.0.1:5900"), "{launcher}: {said}");

            // EMBRA_VGPU=gl: the card that draws through the host's GPU, QEMU's GL without a window, and the VNC server.
            let (_, said, args) = run(launcher, "Linux", machine, &with_gl, &[("EMBRA_VGPU", "gl")]);
            let args = args.unwrap_or_else(|| panic!("{launcher}: {said}"));
            assert!(pair(&args, "-display", "egl-headless") && pair(&args, "-device", gl_card) && pair(&args, "-vnc", "127.0.0.1:0,password-secret=vncpw"), "{launcher}: {args:?}");
            assert!(!has(&args, "-nographic") && !pair(&args, "-vga", "std") && !pair(&args, "-device", "virtio-gpu-pci"), "{launcher}: {args:?}");
            if !arm {
                assert!(pair(&args, "-vga", "none"), "{launcher}: no second card: {args:?}");
            }
            assert!(said.contains("a virtio-gpu that draws through this host's GPU (EMBRA_VGPU=gl)"), "{launcher}: {said}");
            // The host's render node, named: a character device this user may read and write.
            let (_, said, args) = run(launcher, "Linux", machine, &with_gl, &[("EMBRA_VGPU", "gl"), ("EMBRA_VGPU_RENDERNODE", "/dev/null")]);
            let args = args.unwrap_or_else(|| panic!("{launcher}: {said}"));
            assert!(pair(&args, "-display", "egl-headless,rendernode=/dev/null"), "{launcher}: {args:?}");

            // Refused, each with its reason, and QEMU is not started.
            let plain = root.join("plain-file");
            let refused = [
                ("Linux", without_gl.as_path(), vec![("EMBRA_VGPU", "gl")], "(it is built without virglrenderer)"),
                ("Darwin", with_gl.as_path(), vec![("EMBRA_VGPU", "gl")], "on a Mac it offers a VM no 3D"),
                ("Linux", with_gl.as_path(), vec![("EMBRA_VGPU", "virgl")], "EMBRA_VGPU must be 'gl'"),
                ("Linux", with_gl.as_path(), vec![("EMBRA_VGPU", "gl"), ("EMBRA_VGPU_RENDERNODE", plain.to_str().unwrap())], "is not a render node"),
            ];
            for (system, devices, knobs, why) in refused {
                let (code, said, args) = run(launcher, system, machine, devices, &knobs);
                assert_eq!(code, Some(2), "{launcher} {knobs:?} on {system}: {said}");
                assert!(said.contains(why), "{launcher} {knobs:?} on {system}: {said}");
                assert!(args.is_none(), "{launcher} {knobs:?} on {system}: QEMU was started");
            }

            // The display console's knobs reach the kernel line through the one SMBIOS string, and EMBRA_KIOSK=1 gives the VM the display.
            let (_, said, args) = run(launcher, "Linux", machine, &with_gl, &[("EMBRA_KIOSK", "1"), ("EMBRA_KBD", "de"), ("EMBRA_KIOSK_MODE", "1280x800")]);
            let args = args.unwrap_or_else(|| panic!("{launcher}: {said}"));
            let smbios = args.iter().find(|a| a.starts_with("type=11,value=")).unwrap_or_else(|| panic!("{launcher}: {args:?}"));
            for knob in ["embra.kiosk=1", "embra.kbd=de", "embra.kioskmode=1280x800"] {
                assert!(smbios.split(' ').any(|word| word == knob || word.ends_with(&format!("value={knob}"))), "{launcher}: {knob} in {smbios}");
            }
            assert!(pair(&args, "-vnc", "127.0.0.1:0,password-secret=vncpw"), "{launcher}: EMBRA_KIOSK=1 implies the display: {args:?}");
        }

        // The aarch64 launcher on an x86_64 host: QEMU emulates the processor, whatever /dev/kvm is there.
        let (_, said, args) = run("run-qemu-aarch64.sh", "Linux", "x86_64", &with_gl, &[]);
        let args = args.unwrap_or_else(|| panic!("{said}"));
        assert!(!has(&args, "-accel") && pair(&args, "-cpu", "max"), "{args:?}");
        assert!(said.contains("Acceleration: none (TCG software emulation)"), "{said}");
        // And a PCI device of the host needs KVM there.
        let (code, said, args) = run("run-qemu-aarch64.sh", "Linux", "x86_64", &with_gl, &[("EMBRA_PCI_HOST", "0000:01:00.0")]);
        assert!(code == Some(2) && said.contains("EMBRA_PCI_HOST needs KVM on an aarch64 host") && args.is_none(), "{code:?}: {said}");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The seed scripts' check of a running VM (scripts/lib/vm-guard.sh),
    /// with stand-ins on `PATH` for `pgrep`, `ps`, `lsof` and `qemu-img`, as
    /// a Mac has it: `ps` gives a whole command on one line. A QEMU runs
    /// the image when any drive of its command line is the image, the first
    /// often being the firmware's flash (run-qemu.sh's UEFI path), or an
    /// overlay with the image in its chain (an `EMBRA_INSTANCE` disk); a
    /// QEMU running another image does not stop the seed; one whose drives
    /// cannot be told does. What such a QEMU has open is not told here
    /// either, as another user's is not. The two scripts of the backup run
    /// this check as well, and none has a copy of it.
    #[cfg(unix)]
    #[test]
    fn the_seed_scripts_see_a_vm_that_runs_the_image_whichever_drive_holds_it() {
        use std::os::unix::fs::PermissionsExt;
        use std::process::Command;
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        for script in ["scripts/seed-state.sh", "scripts/seed-state-mac.sh"] {
            let text = std::fs::read_to_string(repo.join(script)).unwrap();
            assert!(text.contains("source \"$SCRIPT_DIR/lib/vm-guard.sh\"\n\ncheck_no_vm_using_image\n"), "{script} runs the shared check");
        }
        for script in ["scripts/seed-state.sh", "scripts/seed-state-mac.sh", "scripts/embraos-backup.sh", "scripts/embraos-backup-mac.sh"] {
            let text = std::fs::read_to_string(repo.join(script)).unwrap();
            assert!(text.contains("source \"$SCRIPT_DIR/lib/vm-guard.sh\"\n"), "{script}");
            assert!(!text.contains("check_no_vm_using_image() {") && !text.contains("pgrep"), "{script} keeps no check of its own");
        }
        let root = std::env::temp_dir().join(format!("embra-vm-guard-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let bin = root.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let stand_in = |name: &str, text: &str| {
            std::fs::write(bin.join(name), text).unwrap();
            std::fs::set_permissions(bin.join(name), std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        // pgrep names the pids of $STANDIN_PIDS, and fails without one; ps
        // prints the command line kept for the pid, and lsof the directory
        // it was started in; qemu-img prints the chain kept beside the
        // file, and fails without one. No process has a pid over 4194304,
        // so /proc says nothing of these.
        stand_in("pgrep", "#!/bin/sh\n[ -n \"$STANDIN_PIDS\" ] || exit 1\nfor p in $STANDIN_PIDS; do echo \"$p\"; done\n");
        stand_in("ps", "#!/bin/sh\n[ \"$1 $2 $3 $4\" = \"-ww -o args= -p\" ] || exit 2\ncat \"$STANDIN_DIR/args-$5\"\n");
        // -n -P: no name is looked up for an address the process speaks to, which takes lsof its time.
        stand_in("lsof", "#!/bin/sh\n[ \"$1 $2 $3 $4 $6 $7 $8\" = \"-n -P -a -p -d cwd -Fn\" ] || exit 2\nprintf 'p%s\\nfcwd\\nn%s\\n' \"$5\" \"$STANDIN_CWD\"\n");
        stand_in("qemu-img", "#!/bin/sh\n[ \"$1 $2 $3 $4\" = \"info -U --backing-chain --output=json\" ] || exit 2\ncat \"$5.chain\" 2>/dev/null\n");
        let image = root.join("output/images/embraos.img");
        std::fs::create_dir_all(image.parent().unwrap()).unwrap();
        for file in [&image, &root.join("other.img"), &root.join("code.fd"), &root.join("vars.fd")] {
            std::fs::write(file, b"\xeb\x63\x90 raw").unwrap();
        }
        let overlay = |name: &str, under: &Path| {
            let file = root.join(name);
            std::fs::write(&file, b"QFI\xfb\0\0\0\x03").unwrap();
            let chain = format!("[\n    {{\n        \"full-backing-filename\": \"{}\",\n        \"filename\": \"{}\"\n    }}\n]\n", under.display(), file.display());
            std::fs::write(root.join(format!("{name}.chain")), chain).unwrap();
            file
        };
        let ours = overlay("embraos-instance-1.qcow2", &image);
        let theirs = overlay("embraos-instance-2.qcow2", &root.join("other.img"));
        let unread = root.join("embraos-instance-3.qcow2");
        std::fs::write(&unread, b"QFI\xfb\0\0\0\x03").unwrap();
        let firmware = format!("-drive if=pflash,format=raw,readonly=on,file={} -drive if=pflash,format=raw,file={}", root.join("code.fd").display(), root.join("vars.fd").display());
        let lib = repo.join("scripts/lib/vm-guard.sh");
        let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap_or_default());
        // The QEMUs of the host, by pid, and where they were started: what
        // the check says of them.
        let started_in = std::cell::RefCell::new(root.clone());
        let check = |qemus: &[&str]| -> (Option<i32>, String) {
            let mut pids = Vec::new();
            for (i, args) in qemus.iter().enumerate() {
                let pid = 5_000_000 + i;
                std::fs::write(root.join(format!("args-{pid}")), format!("{args}\n")).unwrap();
                pids.push(pid.to_string());
            }
            let out = Command::new("bash")
                .arg("-c")
                .arg(r#". "$1"; die() { echo "ERROR: $*" >&2; exit 1; }; IMAGE="$2"; EMBRAOS_ROOT="$3"; check_no_vm_using_image; echo clear"#)
                .arg("check")
                .arg(&lib)
                .arg(&image)
                .arg(&root)
                .env("PATH", &path)
                .env("STANDIN_PIDS", pids.join(" "))
                .env("STANDIN_DIR", &root)
                .env("STANDIN_CWD", started_in.borrow().as_path())
                .output()
                .unwrap();
            (out.status.code(), format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr)))
        };
        let refused = |qemus: &[&str], why: &str| {
            let (code, said) = check(qemus);
            assert_eq!(code, Some(1), "{qemus:?}: {said}");
            assert!(said.starts_with("ERROR: ") && said.contains(why), "{qemus:?}: {said}");
        };
        let clear = |qemus: &[&str]| assert_eq!(check(qemus), (Some(0), "clear\n".to_string()), "{qemus:?}");

        clear(&[]);
        // The image after the firmware's two files, as run-qemu.sh's UEFI
        // path has it; named from the repository's root, as the launcher does.
        refused(&[&format!("qemu-system-x86_64 -m 4G {firmware} -drive file={},format=raw,if=virtio", image.display())], "is running with this image");
        refused(&[&format!("qemu-system-x86_64 {firmware} -drive file=output/images/embraos.img,format=raw,if=none,id=target")], "is running with this image");
        clear(&[&format!("qemu-system-x86_64 {firmware} -drive file={},format=raw,if=virtio", root.join("other.img").display())]);
        // An instance's overlay: the image in its chain, or another one.
        refused(&[&format!("qemu-system-x86_64 {firmware} -drive file={},format=qcow2,if=virtio", ours.display())], "under an overlay");
        clear(&[&format!("qemu-system-x86_64 {firmware} -drive file={},format=qcow2,if=virtio", theirs.display())]);
        // Two QEMUs, the second on the image.
        refused(&[&format!("qemu-system-x86_64 {firmware} -drive file={},format=qcow2", theirs.display()), &format!("qemu-system-aarch64 -drive file={},format=raw", image.display())], "is running with this image");
        // A drive that no file= names: a short option's, QEMU's own `-blockdev`, and its JSON form, in which libvirt writes it.
        for line in [
            format!("qemu-system-x86_64 -hda {} -m 4G", image.display()),
            format!("qemu-system-x86_64 -m 4G --cdrom {}", image.display()),
            format!("qemu-system-x86_64 -blockdev driver=file,node-name=d0,filename={} -device virtio-blk-pci,drive=d0", image.display()),
            format!("qemu-system-x86_64 -drive driver=raw,file.driver=file,file.filename={} -m 4G", image.display()),
            format!("qemu-system-x86_64 -blockdev {{\"driver\":\"file\",\"filename\":\"{}\",\"node-name\":\"d0\"}} -m 4G", image.display()),
        ] {
            refused(&[&line], "is running with this image");
            clear(&[&line.replace("output/images/embraos.img", "other.img")]);
        }
        // QEMU under Proxmox's name for it, and the two programs of QEMU's that serve an image to others.
        for line in [
            format!("/usr/bin/kvm -id 100 -name embraos -drive file={},if=none,id=drive-virtio0,format=raw -m 4G", image.display()),
            format!("qemu-storage-daemon --blockdev driver=file,node-name=disk,filename={} --export type=nbd,id=e,node-name=disk", image.display()),
        ] {
            refused(&[&line], "is running with this image");
            clear(&[&line.replace("output/images/embraos.img", "other.img")]);
        }
        // A bare argument is no drive that can be told from one line.
        for line in [format!("qemu-nbd -c /dev/nbd0 {}", image.display()), format!("kvm {} -m 4G", image.display()), format!("/usr/bin/kvm {}", image.display())] {
            refused(&[&line], "could not be determined");
        }
        clear(&["sh /srv/kvm/start.sh -image embraos.img"]);
        // Drives that cannot be told: an overlay whose chain is not had, no file= at all.
        refused(&[&format!("qemu-system-x86_64 {firmware} -drive file={},format=qcow2", unread.display())], "could not be determined");
        refused(&["qemu-system-x86_64 -nographic -kernel bzImage embraos"], "could not be determined");
        // A file that is not there names no image, so it is not another one.
        refused(&["qemu-system-x86_64 -drive file=/nowhere/embraos.img,format=raw"], "could not be determined");
        // A path with a blank, in the middle of an argument and at its end,
        // where `ps` puts the next arguments right behind it.
        let blank = root.join("my images");
        std::fs::create_dir_all(&blank).unwrap();
        std::os::unix::fs::symlink(&image, blank.join("embraos.img")).unwrap();
        std::fs::write(blank.join("other.img"), b"\xeb\x63\x90 raw").unwrap();
        refused(&[&format!("qemu-system-aarch64 {firmware} -drive file={},format=raw,if=virtio -m 4G", blank.join("embraos.img").display())], "is running with this image");
        refused(&[&format!("qemu-system-aarch64 -drive if=none,file={} -smbios type=11,value=x -m 4G", blank.join("embraos.img").display())], "is running with this image");
        clear(&[&format!("qemu-system-aarch64 {firmware} -drive if=none,file={} -m 4G", blank.join("other.img").display())]);
        // A relative path is of the directory the QEMU was started in, not
        // of the checkout: the image from another one, and another image by
        // the words of the checkout's.
        *started_in.borrow_mut() = blank.clone();
        refused(&["qemu-system-aarch64 -drive file=embraos.img,format=raw"], "is running with this image");
        let elsewhere = root.join("elsewhere");
        std::fs::create_dir_all(elsewhere.join("output/images")).unwrap();
        std::fs::write(elsewhere.join("output/images/embraos.img"), b"\xeb\x63\x90 raw").unwrap();
        *started_in.borrow_mut() = elsewhere;
        clear(&["qemu-system-aarch64 -drive file=output/images/embraos.img,format=raw"]);
        *started_in.borrow_mut() = std::path::PathBuf::new();
        refused(&["qemu-system-aarch64 -drive file=output/images/embraos.img,format=raw"], "could not be determined");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The same check beside processes that run, whose arguments and whose
    /// directory the kernel gives exactly. A stand-in called
    /// `qemu-system-x86_64` waits until the test lets it go, and `pgrep`
    /// names it alone. The image is found by any path to it: with a blank,
    /// with a comma (QEMU writes it twice), relative, through a link, by a
    /// name without `embraos` in it, under an overlay whose own path has a
    /// blank. What is no QEMU is passed over, whatever its line says: the
    /// launcher's shell, the seed script itself on an image in a directory
    /// called qemu. A VM of something else whose drives cannot be told stops
    /// nothing, and neither does an embraOS VM whose line does not tell them:
    /// what it has open does.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_seed_scripts_find_a_running_vms_image_by_whatever_path_it_was_given() {
        use std::os::unix::fs::PermissionsExt;
        use std::process::{Command, Stdio};
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let root = std::env::temp_dir().join(format!("embra-vm-guard-live-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let bin = root.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let program = |name: &str, text: &str| {
            std::fs::write(bin.join(name), text).unwrap();
            std::fs::set_permissions(bin.join(name), std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        // It says that it runs, and ends when its input does.
        const WAITS: &str = "#!/bin/sh\necho up\nread gone\n";
        program("qemu-system-x86_64", "#!/bin/sh\nif [ -n \"$STANDIN_OPENS\" ]; then exec 7<\"$STANDIN_OPENS\"; fi\necho up\nread gone\n");
        program("run-qemu.sh", WAITS);
        for name in ["kvm", "qemu-nbd", "qemu-storage-daemon"] {
            program(name, WAITS);
        }
        program("pgrep", "#!/bin/sh\n[ \"$*\" = '-f qemu|kvm' ] || exit 2\necho \"$STANDIN_PID\"\n");
        program("qemu-img", "#!/bin/sh\ncat \"$5.chain\" 2>/dev/null\n");
        let raw = |path: &str| {
            let file = root.join(path);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(&file, b"\xeb\x63\x90 raw").unwrap();
            file.display().to_string()
        };
        let lib = repo.join("scripts/lib/vm-guard.sh");
        let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap_or_default());
        let opens = std::cell::RefCell::new(String::new());
        let check = |image: &str, program: &str, args: &[&str], from: &Path| -> String {
            // Through its interpreter, as the kernel starts a script (the same command line): a file written a
            // moment ago, run by its own name, can be refused as busy while another test's child is being started.
            let mut vm = Command::new("/bin/sh").arg(bin.join(program)).args(args).current_dir(from).env("STANDIN_OPENS", opens.borrow().as_str()).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
            let mut up = [0u8; 3];
            std::io::Read::read_exact(vm.stdout.as_mut().unwrap(), &mut up).unwrap();
            let out = Command::new("bash")
                .arg("-c")
                .arg(r#"set -euo pipefail; . "$1"; die() { echo "ERROR: $*"; exit 1; }; IMAGE="$2"; EMBRAOS_ROOT=/nowhere; check_no_vm_using_image; echo clear"#)
                .args(["check", lib.to_str().unwrap(), image])
                .env("PATH", &path)
                .env("STANDIN_PID", vm.id().to_string())
                .output()
                .unwrap();
            drop(vm.stdin.take());
            vm.wait().unwrap();
            let said = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
            ["is running with this image under an overlay", "is running with this image", "could not be determined", "clear"].into_iter().find(|w| said.contains(w)).map(str::to_string).unwrap_or(said)
        };
        const QEMU: &str = "qemu-system-x86_64";
        const RUNS: &str = "is running with this image";
        let image = raw("my images/embraos.img");
        let other = raw("elsewhere/embraos.img");
        let drive = |file: &str| format!("file={file},format=raw,if=virtio");
        assert_eq!(check(&image, QEMU, &["-m", "4G", "-drive", &drive(&image)], &root), RUNS);
        assert_eq!(check(&image, QEMU, &["-drive", &format!("if=none,file={image}")], &root), RUNS);
        assert_eq!(check(&image, QEMU, &["-drive", &drive(&other)], &root), "clear");
        // Relative, from its own directory; the same words from another one.
        assert_eq!(check(&image, QEMU, &["-drive", &drive("embraos.img")], &root.join("my images")), RUNS);
        assert_eq!(check(&image, QEMU, &["-drive", &drive("embraos.img")], &root.join("elsewhere")), "clear");
        // A comma in the path, a link to the image, a name of the operator's.
        let comma = raw("a,b/embraos.img");
        assert_eq!(check(&comma, QEMU, &["-drive", &drive(&comma.replace(',', ",,"))], &root), RUNS);
        std::os::unix::fs::symlink(&image, root.join("link.img")).unwrap();
        assert_eq!(check(&image, QEMU, &["-drive", &drive(root.join("link.img").to_str().unwrap())], &root), RUNS);
        let named = raw("disks/first.img");
        assert_eq!(check(&named, QEMU, &["-drive", &drive(&named)], &root), RUNS);
        // An overlay, its path and its base's with a blank each.
        let overlay = root.join("my images/embraos-instance-1.qcow2");
        std::fs::write(&overlay, b"QFI\xfb\0\0\0\x03").unwrap();
        std::fs::write(root.join("my images/embraos-instance-1.qcow2.chain"), format!("[\n    {{\n        \"full-backing-filename\": \"{image}\",\n    }}\n]\n")).unwrap();
        let on_overlay = format!("file={},format=qcow2,if=virtio", overlay.display());
        assert_eq!(check(&image, QEMU, &["-drive", &on_overlay], &root), "is running with this image under an overlay");
        assert_eq!(check(&other, QEMU, &["-drive", &on_overlay], &root), "clear");
        // A name QEMU has written in its own escapes is not told apart by the line. What the process has open was read, and the image is not there.
        std::fs::write(root.join("my images/embraos-instance-1.qcow2.chain"), "[\n    {\n        \"full-backing-filename\": \"/data/bl\\u00e4tter/embraos.img\",\n    }\n]\n").unwrap();
        assert_eq!(check(&other, QEMU, &["-drive", &on_overlay], &root), "clear");
        assert_eq!(check(&image, QEMU, &["-blockdev", "driver=raw,embraos"], &root), "clear");
        assert_eq!(check(&image, QEMU, &["-blockdev", "driver=raw,node-name=disk"], &root), "clear");
        // A drive without file=, in front of one that has it.
        assert_eq!(check(&named, QEMU, &["-hda", &named, "-drive", &drive(&other)], &root), RUNS);
        assert_eq!(check(&named, QEMU, &["-drive", &drive(&other), &named], &root), RUNS);
        assert_eq!(check(&named, QEMU, &["-hda", "first.img"], &root.join("disks")), RUNS);
        assert_eq!(check(&named, QEMU, &["-hda", &other, "-kernel", "/nowhere"], &root), "clear");
        // What it has open says it whatever its line says: a drive that came while it ran, the image under an overlay whose chain nobody could read.
        *opens.borrow_mut() = named.clone();
        assert_eq!(check(&named, QEMU, &["-m", "4G"], &root), RUNS);
        assert_eq!(check(&named, QEMU, &["-drive", &on_overlay], &root), RUNS);
        assert_eq!(check(&image, QEMU, &["-m", "4G"], &root), "clear");
        std::fs::hard_link(&named, root.join("another-name.img")).unwrap();
        assert_eq!(check(root.join("another-name.img").to_str().unwrap(), QEMU, &["-m", "4G"], &root), RUNS, "by what it is and not by its name");
        opens.borrow_mut().clear();
        // Proxmox's name for QEMU, and QEMU's two programs that serve an image to others.
        for (program, args) in [("kvm", vec!["-drive".to_string(), drive(&image)]), ("kvm", vec![image.clone(), "-m".into(), "4G".into()]), ("qemu-nbd", vec!["-c".into(), "/dev/nbd0".into(), image.clone()]), ("qemu-nbd", vec![image.clone()]), ("qemu-storage-daemon", vec!["--blockdev".into(), format!("driver=file,node-name=disk,filename={image}")])] {
            let args: Vec<&str> = args.iter().map(String::as_str).collect();
            assert_eq!(check(&image, program, &args, &root), RUNS, "{program} {args:?}");
            assert_eq!(check(&other, program, &args, &root), "clear", "{program} {args:?}");
        }
        // No QEMU: the launcher's shell, whose line names an image.
        assert_eq!(check(&image, "run-qemu.sh", &[&other], &root), "clear");
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// The VM's processor model. Where the launcher accelerates the VM (KVM,
    /// HVF) and `EMBRA_CPU` names no other, it is this machine's own,
    /// `-cpu host`: a guest under hardware virtualisation runs on the
    /// processor itself, with whatever instruction sets it has. Where
    /// nothing accelerates it, the x86_64 launcher names none (QEMU's own
    /// default: `host` is no model TCG emulates) and the aarch64 launcher
    /// names `max`. `EMBRA_CPU` names another model on either, on the
    /// firmware's path and on the direct one, and the x86_64 launcher says
    /// which model the VM has. One host runs one of the two Linux cases of
    /// the x86_64 launcher, by whether it may use KVM; the aarch64
    /// launcher's KVM case needs an aarch64 host and is not run here.
    #[cfg(unix)]
    #[test]
    fn the_launchers_run_an_accelerated_vm_on_this_machines_own_processor_model() {
        use std::os::unix::fs::PermissionsExt;
        use std::process::Command;
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let root = std::env::temp_dir().join(format!("embra-launcher-cpu-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let bin = root.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let script = |name: &str, text: &str| {
            std::fs::write(bin.join(name), text).unwrap();
            std::fs::set_permissions(bin.join(name), std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        const QEMU: &str = "#!/bin/sh\nif [ \"$1\" = -device ] && [ \"$2\" = help ]; then exit 0; fi\nfor a in \"$@\"; do printf '%s\\n' \"$a\"; done > \"$STANDIN_ARGS\"\n";
        script("qemu-system-x86_64", QEMU);
        script("qemu-system-aarch64", QEMU);
        script("uname", "#!/bin/sh\nif [ \"${1:-}\" = -m ]; then echo \"$STANDIN_MACHINE\"; else echo \"$STANDIN_SYSTEM\"; fi\n");
        for file in ["disk.img", "code.fd", "vars.fd", "bzImage", "Image", "initramfs.cpio.gz"] {
            std::fs::write(root.join(file), b"stand-in").unwrap();
        }
        let args_file = root.join("qemu.args");
        let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap_or_default());
        // One run: the launcher, the host's system and machine, the knobs. What it said, and the models QEMU was given.
        let run = |launcher: &str, system: &str, machine: &str, knobs: &[(&str, &str)]| -> (String, Vec<String>, bool) {
            let _ = std::fs::remove_file(&args_file);
            let mut command = Command::new("bash");
            command
                .current_dir(&root)
                .arg(repo.join("scripts").join(launcher))
                .arg(root.join("disk.img"))
                .stdin(std::process::Stdio::null())
                .env_clear()
                .env("PATH", &path)
                .env("TMPDIR", &root)
                .env("EMBRA_FW_CODE", root.join("code.fd"))
                .env("EMBRA_FW_VARS", root.join("vars.fd"))
                .env("STANDIN_ARGS", &args_file)
                .env("STANDIN_SYSTEM", system)
                .env("STANDIN_MACHINE", machine);
            for (key, value) in knobs {
                command.env(key, value);
            }
            let out = command.output().expect("bash runs the launcher");
            let said = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
            let args: Vec<String> = std::fs::read_to_string(&args_file).unwrap_or_else(|_| panic!("{launcher}: QEMU was started: {said}")).lines().map(str::to_string).collect();
            let models = args.windows(2).filter(|w| w[0] == "-cpu").map(|w| w[1].clone()).collect();
            (said, models, args.iter().any(|a| a == "-accel"))
        };
        let kvm_usable = {
            let kvm = std::ffi::CString::new("/dev/kvm").unwrap();
            // SAFETY: a NUL-terminated path that lives across the call.
            unsafe { libc::access(kvm.as_ptr(), libc::R_OK | libc::W_OK) == 0 }
        };

        // A Mac: HVF, and the machine's own processor on both launchers.
        for (launcher, machine) in [("run-qemu.sh", "x86_64"), ("run-qemu-aarch64.sh", "arm64")] {
            let (said, models, accelerated) = run(launcher, "Darwin", machine, &[]);
            assert!(accelerated, "{launcher}: {said}");
            assert_eq!(models, ["host"], "{launcher} on a Mac: {said}");
        }
        let (said, ..) = run("run-qemu.sh", "Darwin", "x86_64", &[]);
        assert!(said.contains("\n  CPU model: host (this machine's processor; EMBRA_CPU names another)\n"), "{said}");

        // Linux, x86_64: the machine's own under KVM, and no model named where this host has none.
        let (said, models, accelerated) = run("run-qemu.sh", "Linux", "x86_64", &[]);
        assert_eq!(accelerated, kvm_usable, "{said}");
        if kvm_usable {
            assert_eq!(models, ["host"], "{said}");
        } else {
            assert_eq!(models, Vec::<String>::new(), "{said}");
            assert!(said.contains("\n  CPU model: QEMU's own (nothing accelerates this VM: a plain x86-64 without AVX)\n"), "{said}");
        }
        // The aarch64 launcher on an x86_64 host has nothing to accelerate with: every instruction set QEMU emulates.
        let (said, models, accelerated) = run("run-qemu-aarch64.sh", "Linux", "x86_64", &[]);
        assert!(!accelerated, "{said}");
        assert_eq!(models, ["max"], "{said}");

        // A model the operator names, accelerated or not.
        for (launcher, system, machine) in [("run-qemu.sh", "Darwin", "x86_64"), ("run-qemu.sh", "Linux", "x86_64"), ("run-qemu-aarch64.sh", "Linux", "x86_64")] {
            let (said, models, _) = run(launcher, system, machine, &[("EMBRA_CPU", "qemu64")]);
            assert_eq!(models, ["qemu64"], "{launcher} on {system}: {said}");
        }
        let (said, ..) = run("run-qemu.sh", "Linux", "x86_64", &[("EMBRA_CPU", "Nehalem")]);
        assert!(said.contains("\n  CPU model: Nehalem (EMBRA_CPU)\n"), "{said}");

        // The direct path, without the firmware: the same model on its own command line.
        for (launcher, machine) in [("run-qemu.sh", "x86_64"), ("run-qemu-aarch64.sh", "arm64")] {
            let (said, models, accelerated) = run(launcher, "Darwin", machine, &[("EMBRA_BOOT", "direct")]);
            assert!(accelerated, "{launcher}: {said}");
            assert_eq!(models, ["host"], "{launcher}, the direct path: {said}");
            let (said, models, _) = run(launcher, "Darwin", machine, &[("EMBRA_BOOT", "direct"), ("EMBRA_CPU", "qemu64")]);
            assert_eq!(models, ["qemu64"], "{launcher}, the direct path: {said}");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The two launchers with stand-ins on `PATH` for QEMU and for
    /// `qemu-img` (scripts/lib/instances.sh). Without the two options a
    /// launch is what it was and three forwards more: the swarm page, the
    /// swarm's links and the ledger's database, on every host interface
    /// like the web console's.
    /// `EMBRA_INSTANCE=<n>` moves every forward up by 100 for each and the
    /// VNC display to `:<n>`, and gives the VM a disk of its own, an overlay
    /// of the image that is made once: set, even to 0, the VM never writes
    /// the image. The overlay is refused once the image was built again,
    /// whatever the VM wrote since, with the command that removes it. A
    /// disk named `*.qcow2` and the installer's target are used as named.
    /// `EMBRA_SWARM_NET` adds one card after the first, on a segment bound
    /// to the host's loopback, with a hardware address of the instance's.
    #[cfg(unix)]
    #[test]
    fn both_launchers_forward_the_swarms_link_and_shift_every_forward_by_the_instance() {
        use std::os::unix::fs::PermissionsExt;
        use std::process::Command;
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let root = std::env::temp_dir().join(format!("embra-launcher-instances-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let bin = root.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let script = |name: &str, text: &str| {
            std::fs::write(bin.join(name), text).unwrap();
            std::fs::set_permissions(bin.join(name), std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        const QEMU: &str = "#!/bin/sh\nfor a in \"$@\"; do printf '%s\\n' \"$a\"; done > \"$STANDIN_ARGS\"\n";
        script("qemu-system-x86_64", QEMU);
        script("qemu-system-aarch64", QEMU);
        // The stand-in writes its arguments down and makes the file its last one names.
        script("qemu-img", "#!/bin/sh\nfor a in \"$@\"; do printf '%s\\n' \"$a\"; last=\"$a\"; done > \"$STANDIN_IMG_ARGS\"\n: > \"$last\"\n");
        for file in ["disk.img", "own.qcow2", "medium.iso", "code.fd", "vars.fd", "bzImage", "Image", "initramfs.cpio.gz"] {
            std::fs::write(root.join(file), b"stand-in").unwrap();
        }
        let (args_file, img_args_file) = (root.join("qemu.args"), root.join("qemu-img.args"));
        let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap_or_default());
        // One run of a launcher on an image with its knobs: its exit code, what it said, QEMU's arguments if QEMU was started, qemu-img's if it was run.
        type Launched = (Option<i32>, String, Option<Vec<String>>, Option<Vec<String>>);
        let run = |launcher: &str, image: &str, knobs: &[(&str, &str)]| -> Launched {
            let _ = std::fs::remove_file(&args_file);
            let _ = std::fs::remove_file(&img_args_file);
            let mut command = Command::new("bash");
            command
                .current_dir(&root)
                .arg(repo.join("scripts").join(launcher))
                .arg(root.join(image))
                .stdin(std::process::Stdio::null())
                .env_clear()
                .env("PATH", &path)
                .env("TMPDIR", &root)
                .env("EMBRA_FW_CODE", root.join("code.fd"))
                .env("EMBRA_FW_VARS", root.join("vars.fd"))
                .env("STANDIN_ARGS", &args_file)
                .env("STANDIN_IMG_ARGS", &img_args_file);
            for (key, value) in knobs {
                command.env(key, value);
            }
            let out = command.output().expect("bash runs the launcher");
            let said = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
            let lines = |file: &Path| std::fs::read_to_string(file).ok().map(|text| text.lines().map(str::to_string).collect::<Vec<_>>());
            (out.status.code(), said, lines(&args_file), lines(&img_args_file))
        };
        // The values of an option, in the order QEMU was given them.
        let values = |args: &[String], option: &str| -> Vec<String> { args.windows(2).filter(|w| w[0] == option).map(|w| w[1].clone()).collect() };
        // The disk's drive as far as its file and its format: the bus after them is each launcher's own.
        let drive_of = |args: &[String]| -> String {
            let drive = values(args, "-drive").into_iter().find(|v| !v.starts_with("if=pflash") && !v.contains("id=medium")).expect("the disk's drive");
            drive.splitn(3, ',').take(2).collect::<Vec<_>>().join(",")
        };
        let forwards = |shift: u32| {
            format!(
                "user,hostfwd=tcp:127.0.0.1:{}-:8443,hostfwd=tcp::{}-:3345,hostfwd=tcp::{}-:3346,hostfwd=tcp::{}-:3347,hostfwd=tcp::{}-:3348",
                8443 + shift,
                3345 + shift,
                3346 + shift,
                3347 + shift,
                3348 + shift
            )
        };
        let at = |file: &str| root.join(file).display().to_string();

        for launcher in ["run-qemu.sh", "run-qemu-aarch64.sh"] {
            // Clean slate for the launcher: the instances' disks are files beside the image.
            for n in 0..10 {
                let _ = std::fs::remove_file(root.join(format!("embraos-instance-{n}.qcow2")));
                let _ = std::fs::remove_file(root.join(format!("embraos-instance-{n}.qcow2.made")));
            }

            // No option: the launch as it was, and the page's and the links' forwards.
            let (code, said, args, img) = run(launcher, "disk.img", &[]);
            let args = args.unwrap_or_else(|| panic!("{launcher}: QEMU was started ({code:?}): {said}"));
            assert_eq!(values(&args, "-nic"), [forwards(0)], "{launcher}: one card, its forwards");
            assert_eq!(drive_of(&args), format!("file={},format=raw", at("disk.img")), "{launcher}: the image itself");
            assert!(img.is_none(), "{launcher}: no disk is made without an instance");
            assert!(said.contains("*:3346→3346 (the swarm page), *:3347→3347 (the swarm's links), *:3348→3348 (the ledger's database)"), "{launcher}: {said}");
            assert!(!said.contains("Instance "), "{launcher}: {said}");

            // An instance: every forward 100 higher for each, a disk of its own made once, the image never written.
            let disk = at("embraos-instance-2.qcow2");
            let (code, said, args, img) = run(launcher, "disk.img", &[("EMBRA_INSTANCE", "2")]);
            let args = args.unwrap_or_else(|| panic!("{launcher}: QEMU was started ({code:?}): {said}"));
            assert_eq!(values(&args, "-nic"), [forwards(200)], "{launcher}");
            assert_eq!(drive_of(&args), format!("file={disk},format=qcow2"), "{launcher}: the instance's own disk");
            assert_eq!(img.as_deref(), Some(&["create", "-q", "-f", "qcow2", "-F", "raw", "-b", at("disk.img").as_str(), disk.as_str()].map(str::to_string)[..]), "{launcher}: an overlay of the image");
            assert!(root.join("embraos-instance-2.qcow2.made").exists(), "{launcher}: the file that says when the overlay was made");
            assert!(said.contains("Instance 2: its disk was made") && said.contains("From this host its web console is on port 3545 and its swarm page on 3546"), "{launcher}: {said}");
            // The next launch takes the disk that is there.
            let (_, said, args, img) = run(launcher, "disk.img", &[("EMBRA_INSTANCE", "2"), ("EMBRA_VNC", "1")]);
            let args = args.unwrap_or_else(|| panic!("{launcher}: {said}"));
            assert!(img.is_none() && drive_of(&args) == format!("file={disk},format=qcow2"), "{launcher}: made once");
            assert_eq!(values(&args, "-vnc"), ["127.0.0.1:2,password-secret=vncpw"], "{launcher}: the instance's display");
            assert!(said.contains("Display: VNC at 127.0.0.1:5902"), "{launcher}: {said}");
            // The direct boot takes the same disk and the same forwards.
            let (_, said, args, _) = run(launcher, "disk.img", &[("EMBRA_INSTANCE", "2"), ("EMBRA_BOOT", "direct"), ("EMBRA_SWARM_NET", "1")]);
            let args = args.unwrap_or_else(|| panic!("{launcher}: {said}"));
            assert_eq!(values(&args, "-nic"), [forwards(200), "socket,mcast=230.0.33.46:13346,localaddr=127.0.0.1,mac=52:54:00:53:57:02".to_string()], "{launcher}: the direct boot");
            assert!(drive_of(&args) == format!("file={disk},format=qcow2"), "{launcher}");
            // Instance 0: the forwards where they are, and still never the image.
            let (_, said, args, img) = run(launcher, "disk.img", &[("EMBRA_INSTANCE", "0")]);
            let args = args.unwrap_or_else(|| panic!("{launcher}: {said}"));
            assert_eq!(values(&args, "-nic"), [forwards(0)], "{launcher}");
            assert_eq!(drive_of(&args), format!("file={},format=qcow2", at("embraos-instance-0.qcow2")), "{launcher}: instance 0 has its own disk too");
            assert!(img.is_some() && !said.contains("From this host its web console"), "{launcher}: {said}");

            // The image was built again: the overlay over it is refused, however lately the VM wrote to it.
            let made = root.join("embraos-instance-2.qcow2.made");
            let long_ago = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
            std::fs::File::options().write(true).open(&made).unwrap().set_modified(long_ago).unwrap();
            std::fs::write(root.join("embraos-instance-2.qcow2"), b"written by the VM just now").unwrap();
            let (code, said, args, img) = run(launcher, "disk.img", &[("EMBRA_INSTANCE", "2")]);
            assert_eq!(code, Some(1), "{launcher}: {said}");
            assert!(said.contains("is an overlay of an image that was built again since it was made") && said.contains(&format!("rm -f '{disk}' '{disk}.made'")), "{launcher}: {said}");
            assert!(args.is_none() && img.is_none(), "{launcher}: nothing is started and nothing made");
            // And one nothing vouches for.
            std::fs::remove_file(&made).unwrap();
            let (code, said, args, _) = run(launcher, "disk.img", &[("EMBRA_INSTANCE", "2")]);
            assert!(code == Some(1) && args.is_none() && said.contains("was built again since"), "{launcher}: {said}");

            // A disk of the operator's own, and the installer's target: as named.
            let (_, said, args, img) = run(launcher, "own.qcow2", &[("EMBRA_INSTANCE", "1")]);
            let args = args.unwrap_or_else(|| panic!("{launcher}: {said}"));
            assert_eq!(drive_of(&args), format!("file={},format=qcow2", at("own.qcow2")), "{launcher}");
            assert!(img.is_none() && values(&args, "-nic") == [forwards(100)], "{launcher}: {args:?}");
            let iso = at("medium.iso");
            let (_, said, args, img) = run(launcher, "disk.img", &[("EMBRA_INSTANCE", "1"), ("EMBRA_ISO", iso.as_str())]);
            let args = args.unwrap_or_else(|| panic!("{launcher}: {said}"));
            assert!(img.is_none() && drive_of(&args) == format!("file={},format=raw", at("disk.img")), "{launcher}: the installer writes the disk it was given: {args:?}");
            assert_eq!(values(&args, "-nic"), [forwards(100)], "{launcher}");

            // The shared segment: one more card, after the first, on the host's loopback.
            let (_, said, args, _) = run(launcher, "disk.img", &[("EMBRA_SWARM_NET", "1")]);
            let args = args.unwrap_or_else(|| panic!("{launcher}: {said}"));
            assert_eq!(values(&args, "-nic"), [forwards(0), "socket,mcast=230.0.33.46:13346,localaddr=127.0.0.1,mac=52:54:00:53:57:00".to_string()], "{launcher}");
            assert_eq!(drive_of(&args), format!("file={},format=raw", at("disk.img")), "{launcher}: the segment alone makes no instance");
            assert!(said.contains("hardware address 52:54:00:53:57:00") && said.contains("/network static <card> 10.33.46.10/24"), "{launcher}: {said}");
            assert!(said.contains("the swarm runs over the card's link-local address"), "{launcher}: no address is needed on the segment: {said}");
            let (_, said, args, _) = run(launcher, "disk.img", &[("EMBRA_SWARM_NET", "239.1.2.3:4000"), ("EMBRA_INSTANCE", "3")]);
            let args = args.unwrap_or_else(|| panic!("{launcher}: {said}"));
            assert_eq!(values(&args, "-nic"), [forwards(300), "socket,mcast=239.1.2.3:4000,localaddr=127.0.0.1,mac=52:54:00:53:57:03".to_string()], "{launcher}");
            assert!(said.contains("/network static <card> 10.33.46.13/24"), "{launcher}: {said}");

            // Refused, each with its reason, before anything is made or started.
            for (knobs, why) in [
                (vec![("EMBRA_INSTANCE", "10")], "EMBRA_INSTANCE must be one digit, 0 to 9, got '10'"),
                (vec![("EMBRA_INSTANCE", "a")], "EMBRA_INSTANCE must be one digit, 0 to 9, got 'a'"),
                (vec![("EMBRA_SWARM_NET", "yes")], "EMBRA_SWARM_NET must be 1 or <multicast group>:<port>"),
                (vec![("EMBRA_SWARM_NET", "10.0.0.1:4000")], "EMBRA_SWARM_NET must be 1 or <multicast group>:<port>"),
            ] {
                let (code, said, args, img) = run(launcher, "disk.img", &knobs);
                assert_eq!(code, Some(2), "{launcher} {knobs:?}: {said}");
                assert!(said.contains(why) && args.is_none() && img.is_none(), "{launcher} {knobs:?}: {said}");
            }
        }
        // The built image was never written: it is what the rig made it.
        assert_eq!(std::fs::read(root.join("disk.img")).unwrap(), b"stand-in");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// `vfio_qemu_args` (scripts/lib/vfio.sh, run-qemu.sh's EMBRA_PCI_HOST),
    /// on a stand-in `/sys` and `/dev`: a GPU and its sound function of one
    /// slot go on one root port at their own function numbers; each step the
    /// host lacks (the IOMMU, a device of the group on another driver, the
    /// VFIO node, the locked-memory limit, an address) stops the launcher
    /// with the commands that make it.
    #[cfg(unix)]
    #[test]
    fn the_launcher_hands_a_gpu_over_through_vfio_and_says_what_the_host_lacks() {
        use std::process::Command;
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let library = repo.join("scripts/lib/vfio.sh");
        let root = std::env::temp_dir().join(format!("embra-vfio-{}", std::process::id()));
        let (sys, dev) = (root.join("sys"), root.join("dev"));
        let link = |target: &Path, at: &Path| {
            std::fs::create_dir_all(at.parent().unwrap()).unwrap();
            let _ = std::fs::remove_file(at);
            std::os::unix::fs::symlink(target, at).unwrap();
        };
        let device = |addr: &str, driver: Option<&str>, group: Option<&str>| {
            let d = sys.join("devices/pci0000:00").join(addr);
            std::fs::create_dir_all(&d).unwrap();
            link(&d, &sys.join("bus/pci/devices").join(addr));
            let _ = std::fs::remove_file(d.join("driver"));
            if let Some(driver) = driver {
                link(&sys.join("bus/pci/drivers").join(driver), &d.join("driver"));
            }
            let _ = std::fs::remove_file(d.join("iommu_group"));
            if let Some(group) = group {
                let g = sys.join("kernel/iommu_groups").join(group);
                link(&g, &d.join("iommu_group"));
                link(&d, &g.join("devices").join(addr));
            }
        };
        let tree = || {
            let _ = std::fs::remove_dir_all(&root);
            device("0000:08:00.0", Some("vfio-pci"), Some("16"));
            device("0000:08:00.1", Some("vfio-pci"), Some("16"));
            device("0000:00:01.1", Some("pcieport"), Some("16"));
            std::fs::create_dir_all(dev.join("vfio")).unwrap();
            std::fs::write(dev.join("vfio/16"), "").unwrap();
        };
        let run = |locked: &str, list: &str| {
            let out = Command::new("bash").arg(&library).arg("vfio_qemu_args").arg(&sys).arg(&dev).arg("8192").arg(locked).arg(list).output().unwrap();
            (out.status.success(), String::from_utf8_lossy(&out.stdout).into_owned(), String::from_utf8_lossy(&out.stderr).into_owned())
        };

        tree();
        let (ok, args, err) = run("unlimited", "08:00.0,0000:08:00.1");
        assert!(ok, "{err}");
        assert_eq!(
            args,
            "-device\npcie-root-port,id=embra-pci1,chassis=1,slot=1\n-device\nvfio-pci,host=0000:08:00.0,bus=embra-pci1,addr=00.0,multifunction=on\n-device\nvfio-pci,host=0000:08:00.1,bus=embra-pci1,addr=00.1\n"
        );
        let (ok, args, _) = run(&(8192 * 1024).to_string(), "0000:08:00.0");
        assert!(ok && args.ends_with("vfio-pci,host=0000:08:00.0,bus=embra-pci1,addr=00.0\n"), "one function alone: no multifunction ({args})");

        let refused: [(&str, &str, &dyn Fn(), &str); 6] = [
            ("unlimited", "08:00", &|| (), "lspci -D shows them"),
            ("unlimited", "0000:09:00.0", &|| (), "no PCI device 0000:09:00.0"),
            ("unlimited", "08:00.0", &|| device("0000:08:00.0", Some("vfio-pci"), None), "intel_iommu=on"),
            ("unlimited", "08:00.0", &|| device("0000:08:00.1", Some("snd_hda_intel"), Some("16")), "/sys/bus/pci/devices/0000:08:00.1/driver/unbind    # from snd_hda_intel"),
            ("unlimited", "08:00.0", &|| std::fs::remove_file(dev.join("vfio/16")).unwrap(), "70-embraos-vfio.rules"),
            ("65536", "08:00.0", &|| (), "memlock unlimited"),
        ];
        for (locked, list, change, said) in refused {
            tree();
            change();
            let (ok, args, err) = run(locked, list);
            assert!(!ok && args.is_empty() && err.contains(said), "{said}: {err}");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    /// scripts/build-image.sh on a Mac, run from a stand-in checkout that
    /// holds the script, its aarch64 twin and two library files (the
    /// hand-off's own and the path stand-ins': nothing else is read before
    /// the container), with stand-in `uname`, `docker`, `trunk` and `rustup`.
    /// The web bundle is built on the host and read back there, then the
    /// same script runs in ubuntu:24.04 with the architecture and what was
    /// asked, the checkout at /work, the four named volumes of that
    /// architecture and EMBRA_WEB_UI_BUILT=1. A knob of the build reaches
    /// the container when it is set, and no other does; BUILDROOT_DIR never
    /// does. A worktree's repository is mounted at its own path;
    /// `--buildroot-only` builds no bundle; a bundle that names the checkout
    /// stops the build before the container starts; an architecture the
    /// table has no row for and a flag without its value are said with the
    /// usage line. EMBRA_BUILD_IN_CONTAINER=1 takes the same way on Linux,
    /// and without it Linux goes on to the library, which this checkout
    /// does not hold.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_image_script_hands_the_build_to_a_linux_container_on_a_mac() {
        use std::os::unix::fs::PermissionsExt;
        use std::process::Command;
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let root = std::env::temp_dir().join(format!("embra-hand-off-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (co, bin, log) = (root.join("co"), root.join("bin"), root.join("calls"));
        for d in ["scripts/lib", "crates/embra-web-ui"] {
            std::fs::create_dir_all(co.join(d)).unwrap();
        }
        std::fs::create_dir_all(&bin).unwrap();
        for file in ["scripts/build-image.sh", "scripts/build-image-aarch64.sh", "scripts/lib/mac-container.sh", "scripts/lib/build-paths.sh"] {
            std::fs::copy(repo.join(file), co.join(file)).unwrap();
            std::fs::set_permissions(co.join(file), std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let stand_in = |name: &str, body: &str| {
            std::fs::write(bin.join(name), format!("#!/bin/sh\n{body}\n")).unwrap();
            std::fs::set_permissions(bin.join(name), std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        stand_in("docker", "echo docker >> \"$CALLS\"; for a in \"$@\"; do printf '[%s]\\n' \"$a\"; done > \"$CALLS.docker\"");
        let pinned = std::fs::read_to_string(repo.join("scripts/lib/build-paths.sh")).unwrap();
        let pinned = pinned.lines().find_map(|l| l.strip_prefix("TRUNK_VERSION_PIN=\"")).and_then(|l| l.strip_suffix('"')).expect("trunk's pin").to_string();
        stand_in("trunk", &(format!("[ \"$1\" != --version ] || {{ echo 'trunk {pinned}'; exit 0; }}\n") + "mkdir -p dist && printf '<html>%s</html>\\n' \"${BUNDLE_SAYS:-bundle}\" > dist/index.html && echo \"trunk $*\" >> \"$CALLS\""));
        stand_in("rustup", "echo \"rustup $*\" >> \"$CALLS\"");
        let on_a_mac = |yes: bool| {
            if yes {
                stand_in("uname", "echo Darwin");
            } else {
                let _ = std::fs::remove_file(bin.join("uname"));
            }
        };
        let run = |script: &str, args: &[&str], env: &[(&str, &str)]| -> (Option<i32>, String, String) {
            let _ = std::fs::remove_file(&log);
            let _ = std::fs::remove_file(log.with_extension("docker"));
            let _ = std::fs::remove_dir_all(co.join("crates/embra-web-ui/dist"));
            let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap_or_default());
            let mut cmd = Command::new("bash");
            cmd.arg(script).args(args).current_dir(&co).env("PATH", path).env("CALLS", &log);
            for knob in ["JOBS", "BUILDROOT_VERSION", "BUILDROOT_COMMIT", "LINUX_KERNEL_VERSION", "RUST_TOOLCHAIN_VERSION", "KERNEL_MIRROR", "RUST_DIST_BASE", "EMBED_BASE", "EMBED_MODEL_REPO", "EMBED_MODEL_NAME", "BUILDROOT_DIR", "EMBRA_BUILD_IN_CONTAINER", "BUNDLE_SAYS"] {
                cmd.env_remove(knob);
            }
            let out = cmd.envs(env.iter().copied()).output().unwrap();
            let calls = std::fs::read_to_string(&log).unwrap_or_default();
            let docker = std::fs::read_to_string(log.with_extension("docker")).unwrap_or_default();
            (out.status.code(), calls, docker + &String::from_utf8_lossy(&out.stderr))
        };
        let words = |docker: &str| -> Vec<String> { docker.split("]\n[").map(|w| w.trim_matches(|c| c == '[' || c == ']' || c == '\n').to_string()).collect() };
        let at_in = |w: &[String], x: &str| w.iter().position(|v| v == x).unwrap_or_else(|| panic!("no `{x}` in {w:?}"));
        let count = |w: &[String], x: &str| w.iter().filter(|v| *v == x).count();

        // x86_64, no knob set.
        on_a_mac(true);
        let (code, calls, docker) = run("scripts/build-image.sh", &["--storage-engine", "fjall"], &[]);
        assert_eq!(code, Some(0), "{docker}");
        assert_eq!(calls, "rustup target add wasm32-unknown-unknown\ntrunk build --release --locked\ndocker\n", "the bundle on the host, then the container");
        let w = words(&docker);
        for (flag, value) in [("-v", format!("{}:/work", co.display())), ("-w", "/work".to_string()), ("-e", "EMBRA_WEB_UI_BUILT=1".into()), ("-e", "FORCE_UNSAFE_CONFIGURE=1".into())] {
            assert_eq!(w[at_in(&w, &value) - 1], flag, "{value}");
        }
        for volume in ["embraos-br-x86_64:/work/buildroot-src", "embraos-target-x86_64:/work/target", "embraos-cargo:/root/.cargo", "embraos-rustup:/root/.rustup"] {
            assert_eq!(w[at_in(&w, volume) - 1], "-v", "{volume}");
        }
        let image = at_in(&w, "ubuntu:24.04");
        assert_eq!(&w[image + 1..image + 3], ["bash", "-c"]);
        let inner = &w[image + 3];
        assert!(inner.contains("git config --global --add safe.directory /work\n") && inner.ends_with("exec ./scripts/build-image.sh ${1+\"$@\"}"), "{inner}");
        assert_eq!(&w[image + 4..], ["build", "--arch", "x86_64", "--storage-engine", "fjall"], "the same script, with what was asked");
        assert_eq!((count(&w, "-v"), count(&w, "-e")), (5, 2), "a clone's checkout and the four volumes; no knob was set: {w:?}");

        // A knob that is set reaches the container; the Buildroot tree's place never does.
        let (code, _, docker) = run("scripts/build-image.sh", &["--storage-engine", "rocksdb"], &[("JOBS", "6"), ("KERNEL_MIRROR", "https://mirror.example/kernel"), ("EMBED_MODEL_NAME", ""), ("BUILDROOT_DIR", "/elsewhere")]);
        assert_eq!(code, Some(0), "{docker}");
        let w = words(&docker);
        for knob in ["JOBS=6", "KERNEL_MIRROR=https://mirror.example/kernel", "EMBED_MODEL_NAME="] {
            assert_eq!(w[at_in(&w, knob) - 1], "-e", "{knob}: set, so handed over (an empty value too)");
        }
        assert_eq!(count(&w, "-e"), 5, "{w:?}");
        assert!(!w.iter().any(|v| v.starts_with("BUILDROOT_DIR=") || v.starts_with("EMBRA_BUILD_IN_CONTAINER=")), "{w:?}");

        // The aarch64 script, --buildroot-only: no bundle, that architecture's volumes.
        let (code, calls, docker) = run("scripts/build-image-aarch64.sh", &["--buildroot-only"], &[]);
        assert_eq!((code, calls.as_str()), (Some(0), "docker\n"), "no bundle with --buildroot-only: {docker}");
        let w = words(&docker);
        assert!(w.iter().any(|v| v == "embraos-br-aarch64:/work/buildroot-src") && w.iter().any(|v| v == "embraos-target-aarch64:/work/target"), "{w:?}");
        assert!(w.ends_with(&["build".into(), "--arch".into(), "aarch64".into(), "--buildroot-only".into()]), "{w:?}");

        // A worktree: its repository's directory at its own path.
        std::fs::write(co.join(".git"), "gitdir: /repo of a worktree/.git/worktrees/co\n").unwrap();
        stand_in("git", "echo \"git $*\" >> \"$CALLS.git\"; echo '/repo of a worktree/.git'");
        let (code, _, docker) = run("scripts/build-image.sh", &["--storage-engine", "fjall"], &[]);
        let asked = std::fs::read_to_string(log.with_extension("git")).unwrap_or_default();
        std::fs::remove_file(co.join(".git")).unwrap();
        std::fs::remove_file(bin.join("git")).unwrap();
        assert_eq!(code, Some(0), "{docker}");
        assert_eq!(asked, format!("git -C {} rev-parse --path-format=absolute --git-common-dir\n", co.display()));
        let w = words(&docker);
        assert_eq!(w[at_in(&w, "/repo of a worktree/.git:/repo of a worktree/.git") - 1], "-v", "{w:?}");
        assert!(at_in(&w, "/repo of a worktree/.git:/repo of a worktree/.git") < at_in(&w, "ubuntu:24.04"));

        // A bundle that names the checkout: no container.
        let named = format!("{}/crates/embra-web-ui/src", co.display());
        let (code, calls, said) = run("scripts/build-image.sh", &["--storage-engine", "fjall"], &[("BUNDLE_SAYS", &named)]);
        assert_eq!(code, Some(1), "{said}");
        assert!(!calls.contains("docker") && said.contains("ERROR: a directory of this build host is in the web bundle:"), "{calls} {said}");

        // What the table has no row for, and a flag without its value: said, with the usage line, and nothing run.
        for (args, error) in [
            (&["--arch", "riscv64", "--storage-engine", "fjall"][..], "ERROR: unknown architecture: riscv64 (x86_64 or aarch64)\n"),
            (&["--storage-engine"][..], "ERROR: --storage-engine needs its value: fjall or rocksdb\n"),
            (&["--storage-engine", "fjall", "--arch"][..], "ERROR: --arch needs its value: x86_64 or aarch64\n"),
            (&["--fast"][..], "ERROR: unknown argument: --fast\n"),
        ] {
            let (code, calls, said) = run("scripts/build-image.sh", args, &[]);
            assert_eq!((code, calls.as_str()), (Some(2), ""), "{args:?}: {said}");
            assert!(said.starts_with(error) && said.contains("\nUsage: ") && said.contains("[--arch <x86_64|aarch64>] --storage-engine <fjall|rocksdb> [--buildroot-only]\n"), "{args:?}: {said}");
        }

        // On Linux: the same way under EMBRA_BUILD_IN_CONTAINER=1, and without it on to the library.
        on_a_mac(false);
        let (code, calls, docker) = run("scripts/build-image.sh", &["--storage-engine", "fjall"], &[("EMBRA_BUILD_IN_CONTAINER", "1")]);
        assert_eq!((code, calls.as_str()), (Some(0), "rustup target add wasm32-unknown-unknown\ntrunk build --release --locked\ndocker\n"), "{docker}");
        assert!(words(&docker).ends_with(&["build".into(), "--arch".into(), "x86_64".into(), "--storage-engine".into(), "fjall".into()]));
        let (code, calls, said) = run("scripts/build-image.sh", &["--storage-engine", "fjall"], &[]);
        assert!(code != Some(0) && calls.is_empty() && said.contains("lib/image-common.sh"), "on Linux the script reads its library next, which is not here: {code:?} {calls} {said}");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// `refuse_output_of_another_arch` (scripts/lib/image-common.sh), on
    /// stand-in Buildroot trees: an output whose compiler is the other
    /// architecture's stops the build with both named, and nothing of it is
    /// removed; one built for this architecture, and one that has built no
    /// compiler, go on. The image script asks before the tree is taken to its
    /// pin and before it looks at the C library, each of which removes an
    /// output, and before Buildroot is configured.
    #[cfg(target_os = "linux")]
    #[test]
    fn an_output_built_for_the_other_architecture_is_refused_and_nothing_is_removed() {
        use std::process::Command;
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let library = repo.join("scripts/lib/image-common.sh");
        let root = std::env::temp_dir().join(format!("embra-other-arch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let output = |name: &str, compilers: &[&str]| {
            let br = root.join(name);
            std::fs::create_dir_all(br.join("output/host/bin")).unwrap();
            std::fs::create_dir_all(br.join("output/build/busybox-1.37.0")).unwrap();
            for gcc in compilers {
                std::fs::write(br.join("output/host/bin").join(gcc), "").unwrap();
            }
            br
        };
        let run = |br: &Path, arch: &str| {
            let out = Command::new("bash")
                .arg("-c")
                .arg("set -euo pipefail; source \"$1\"; refuse_output_of_another_arch \"$2\" \"$3\"; echo went-on")
                .arg("bash")
                .arg(&library)
                .arg(br)
                .arg(arch)
                .current_dir(&repo)
                .output()
                .unwrap();
            (out.status.code(), String::from_utf8_lossy(&out.stdout).to_string() + &String::from_utf8_lossy(&out.stderr))
        };
        let other = output("arm", &["aarch64-buildroot-linux-gnu-gcc"]);
        let (code, said) = run(&other, "x86_64");
        assert_eq!(code, Some(1), "{said}");
        assert!(said.contains("output was built for aarch64, and this build is of x86_64.") && said.contains("BUILDROOT_DIR=<directory>") && said.contains("Nothing was removed.") && !said.contains("went-on"), "{said}");
        assert!(other.join("output/build/busybox-1.37.0").exists() && other.join("output/host/bin/aarch64-buildroot-linux-gnu-gcc").exists(), "the other image's build is as it was");
        assert_eq!(run(&other, "aarch64"), (Some(0), "went-on\n".to_string()), "its own architecture goes on");
        let musl = output("x86-musl", &["x86_64-buildroot-linux-musl-gcc"]);
        assert_eq!(run(&musl, "x86_64").0, Some(0), "another C library of this architecture is the next check's matter");
        assert_eq!(run(&musl, "aarch64").0, Some(1));
        assert_eq!(run(&output("nothing-built", &[]), "x86_64"), (Some(0), "went-on\n".to_string()), "an output without a compiler has built nothing");
        assert_eq!(run(&root.join("no-tree-at-all"), "aarch64").0, Some(0));
        assert_eq!(run(&output("both", &["x86_64-buildroot-linux-gnu-gcc", "aarch64-buildroot-linux-gnu-gcc"]), "x86_64").0, Some(1), "a second compiler beside this architecture's is refused too");

        let script = std::fs::read_to_string(repo.join("scripts/build-image.sh")).unwrap();
        let at = |needle: &str| script.find(needle).unwrap_or_else(|| panic!("no `{needle}` in the image script"));
        let asked = at("\nrefuse_output_of_another_arch \"$BUILDROOT_DIR\" \"$ARCH\"\n");
        assert!(asked < at("\ntake_buildroot \"$BUILDROOT_DIR\" ") && asked < at("\nclean_output_of_another_libc ") && asked < at("make BR2_EXTERNAL="), "before anything is removed or configured, the output of another release among it");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// What macOS's own bash, 3.2, reads of the build: the image script up
    /// to its hand-off, its aarch64 twin, and the two library files the
    /// hand-off sources. None of the four holds syntax bash 4 brought. The
    /// host's system is asked in one place of the build, the hand-off, and
    /// by the two launchers; nothing else under scripts/ tests for a Mac.
    #[test]
    fn a_mac_reads_four_files_of_the_build_none_with_bash_4_syntax_and_is_asked_for_once() {
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let read = |rel: &str| std::fs::read_to_string(repo.join(rel)).unwrap_or_else(|e| panic!("{rel}: {e}"));
        // What bash 4 and later brought, as it is written.
        const BASH_4: &[&str] = &["declare -A", "local -A", "mapfile", "readarray", "coproc", "&>>", "|&", ";;&", ";&\n", "globstar", "local -n", "declare -n", "wait -n", "EPOCHSECONDS", "EPOCHREALTIME", "[[ -v ", "${!", ",,}", "^^}", "@Q}", "[-1]"];
        let hand_off = read("scripts/lib/mac-container.sh");
        let sourced: Vec<&str> = hand_off.lines().filter_map(|l| l.trim().strip_prefix("source \"$root/scripts/lib/")).filter_map(|l| l.strip_suffix('"')).collect();
        assert_eq!(sourced, ["build-paths.sh"], "the hand-off sources the path stand-ins' file alone");
        for file in ["scripts/build-image.sh", "scripts/build-image-aarch64.sh", "scripts/lib/mac-container.sh", "scripts/lib/build-paths.sh"] {
            let text = read(file);
            for (n, line) in text.lines().enumerate() {
                if line.trim_start().starts_with('#') {
                    continue;
                }
                for syntax in BASH_4 {
                    assert!(!format!("{line}\n").contains(syntax), "{file}:{}: `{}` came with bash 4: {line}", n + 1, syntax.trim());
                }
            }
        }
        let mut asked = Vec::new();
        for dir in ["scripts", "scripts/lib"] {
            for entry in std::fs::read_dir(repo.join(dir)).unwrap().flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if !name.ends_with(".sh") {
                    continue;
                }
                let text = std::fs::read_to_string(entry.path()).unwrap();
                if text.lines().any(|l| !l.trim_start().starts_with('#') && l.contains("\"Darwin\"")) {
                    asked.push(format!("{dir}/{name}"));
                }
            }
        }
        asked.sort();
        assert_eq!(asked, ["scripts/build-image.sh", "scripts/run-qemu-aarch64.sh", "scripts/run-qemu.sh"], "who asks whether the host is a Mac");
        assert_eq!(read("scripts/build-image.sh").matches("\"Darwin\"").count(), 1, "the image script asks once, at the hand-off");
    }

    /// Every knob the build reads from its environment reaches the container
    /// when it is set on the host, or is named here as one that does not and
    /// why: the scripts' `${NAME:-default}` reads are the knobs.
    #[test]
    fn every_knob_the_build_reads_reaches_the_container_or_is_named_as_left_out() {
        use std::collections::BTreeSet;
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let read = |rel: &str| std::fs::read_to_string(repo.join(rel)).unwrap_or_else(|e| panic!("{rel}: {e}"));
        // Not handed over, and why.
        const LEFT_OUT: &[(&str, &str)] = &[
            ("BUILDROOT_DIR", "the container's tree is its volume, mounted where the default points"),
            ("EMBRA_WEB_UI_BUILT", "the hand-off sets it: the bundle was built on the host"),
            ("EMBRA_BUILD_IN_CONTAINER", "it asks for the hand-off itself"),
            ("STORAGE_ENGINE", "an argument, handed over as one"),
            ("RUST_TARGET", "the table's, exported to the initramfs script by the build"),
            ("CARGO_HOME", "the container's own, in its volume"),
            ("RUSTUP_HOME", "the container's own, in its volume"),
            ("CARGO_TARGET_DIR", "the container's own, in its volume"),
            ("HOME", "the container's own"),
            ("RUSTFLAGS", "the host's compiler flags are no part of the image's build"),
            ("CARGO_ENCODED_RUSTFLAGS", "the build sets it in the container"),
            ("BR2_DL_DIR", "the build stops where it is set: the kernel's tarball would come from there unread"),
        ];
        let mut read_knobs = BTreeSet::new();
        for file in ["scripts/build-image.sh", "scripts/create_initramfs.sh", "scripts/lib/image-common.sh", "scripts/lib/buildroot-tree.sh", "scripts/lib/build-paths.sh", "scripts/lib/imported-cas.sh", "scripts/lib/disk-layout.sh", "scripts/lib/mac-container.sh"] {
            let text = read(file);
            for (at, _) in text.match_indices("${") {
                let name: String = text[at + 2..].chars().take_while(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || *c == '_').collect();
                if name.len() > 1 && text[at + 2 + name.len()..].starts_with(":-") {
                    read_knobs.insert(name);
                }
            }
        }
        let hand_off = read("scripts/lib/mac-container.sh");
        let handed: BTreeSet<String> = hand_off.lines().find_map(|l| l.strip_prefix("CONTAINER_KNOBS=\"")).and_then(|l| l.strip_suffix('"')).expect("CONTAINER_KNOBS").split(' ').map(String::from).collect();
        assert!(hand_off.contains("\n    for knob in $CONTAINER_KNOBS; do\n"), "each of them is looked at");
        for knob in &read_knobs {
            let left_out = LEFT_OUT.iter().any(|(name, _)| name == knob);
            assert!(handed.contains(knob) != left_out, "{knob} is read from the environment: it reaches the container, or is named as left out (one of the two)");
        }
        for knob in &handed {
            assert!(read_knobs.contains(knob), "{knob} is handed over and nothing reads it");
        }
        assert!(handed.len() >= 9 && read_knobs.contains("JOBS"), "{handed:?}");
    }

    /// The job count a build is given is cargo's too: the script hands it over
    /// as CARGO_BUILD_JOBS before the first compiler it starts, trunk's for the
    /// web console's bundle. Left to itself cargo runs a compiler a processor,
    /// whatever JOBS says.
    #[test]
    fn the_job_count_a_build_is_given_is_cargos_too() {
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let script = std::fs::read_to_string(repo.join("scripts/build-image.sh")).expect("scripts/build-image.sh");
        let line_of = |what: &str| script.lines().position(|l| l.trim_start().starts_with(what)).unwrap_or_else(|| panic!("no line starts with {what:?}"));
        let count = line_of("JOBS=\"${JOBS:-$(nproc)}\"");
        let told = line_of("export CARGO_BUILD_JOBS=\"$JOBS\"");
        assert_eq!(told, count + 1, "cargo is told the count where the count is made");
        let compilers: Vec<usize> = script.lines().enumerate().filter(|(_, l)| {
            let l = l.trim_start();
            l.starts_with("cargo ") || l.contains("&& trunk build ") || l.contains("&& cargo ")
        }).map(|(at, _)| at).collect();
        assert_eq!(compilers.len(), 3, "the bundle, the programs and embra-init: {compilers:?}");
        assert!(compilers.iter().all(|at| *at > told), "no compiler is started before cargo has the count");
        assert_eq!(script.matches("CARGO_BUILD_JOBS=").count(), 1, "set in one place, and never from the caller's own");
    }

    /// The model server's GPU backends are built for both images. Vulkan's
    /// under no condition of an architecture, in the recipe and in what the
    /// recipe selects, with its shader compiler built from the sources
    /// llama.cpp names for it and nothing fetched. CUDA's from a table: the compiler's two parts are the
    /// build host's platform's, the five others the image's, the hash file
    /// has NVIDIA's published sha256 of every part for both platforms at the
    /// recipe's versions, Kconfig lets each host build what NVIDIA has a
    /// compiler for, and both defconfigs ask for it. The aarch64 image alone
    /// has the kernels of the GPU that only an Arm processor carries.
    #[test]
    fn the_model_servers_gpu_backends_are_built_for_both_images() {
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let read = |rel: &str| std::fs::read_to_string(repo.join(rel)).unwrap_or_else(|e| panic!("{rel}: {e}"));
        // Vulkan's backend.
        let server = read("buildroot/package/embra-llama-cpp/embra-llama-cpp.mk");
        let code: String = server.lines().filter(|l| !l.starts_with('#')).map(|l| format!("{l}\n")).collect();
        assert!(code.contains("\t-DGGML_VULKAN=ON \\\n"), "the Vulkan backend is built");
        assert!(!code.contains("BR2_x86_64"), "the model server's recipe has no condition on x86_64");
        assert!(code.contains("\t$(INSTALL) -m 0755 -t $(TARGET_DIR)/usr/lib/llama-cpp $(EMBRA_LLAMA_CPP_BIN)/libggml-vulkan.so\n"), "and installed");
        let selects = read("buildroot/package/embra-llama-cpp/Config.in");
        for package in ["VULKAN_HEADERS", "VULKAN_LOADER"] {
            assert!(selects.lines().any(|l| l.trim() == format!("select BR2_PACKAGE_{package}")), "the recipe selects {package} on either architecture");
        }
        // The backend compiles its shaders on the machine, with a shader compiler built into it. Its sources
        // are embra-shaderc's, the four llama.cpp's own list names: left to itself llama.cpp's build fetches
        // them, and a build with other sources than that list's is a compiler llama.cpp never ran.
        assert!(code.contains("\t-DGGML_VULKAN_SHADERC_SOURCE_DIR=$(HOST_EMBRA_SHADERC_DIR) \\\n"), "the backend's shader compiler is built from embra-shaderc's sources, and the build fetches none");
        assert!(code.contains("EMBRA_LLAMA_CPP_DEPENDENCIES += vulkan-headers vulkan-loader host-embra-shaderc host-python3\n"), "which are unpacked before the server is configured");
        assert!(code.contains("EMBRA_LLAMA_CPP_PRE_CONFIGURE_HOOKS += EMBRA_LLAMA_CPP_SHADERC_PINS\n"), "the build stops when embra-shaderc's pins are not the sources llama.cpp names");
        let shaderc = read("buildroot/package/embra-shaderc/embra-shaderc.mk");
        for pin in ["EMBRA_SHADERC_COMMIT", "EMBRA_SHADERC_GLSLANG", "EMBRA_SHADERC_SPIRV_TOOLS", "EMBRA_SHADERC_SPIRV_HEADERS"] {
            let commit = shaderc.lines().find_map(|l| l.strip_prefix(&format!("{pin} = "))).unwrap_or_else(|| panic!("the shaderc recipe sets {pin}"));
            assert!(commit.len() == 40 && commit.bytes().all(|b| b.is_ascii_hexdigit()), "{pin} is a commit: {commit}");
            assert!(code.contains(&format!("$({pin})")), "the server's build compares {pin} with llama.cpp's list");
        }
        assert!(shaderc.contains("\n$(eval $(host-generic-package))\n"), "embra-shaderc builds nothing: llama.cpp's build compiles its sources for the image");
        // The server names its build in every answer. Left to itself the build asks git, and finds Buildroot's.
        let pin = |name: &str| server.lines().find_map(|l| l.strip_prefix(&format!("{name} = "))).unwrap_or_else(|| panic!("the server's recipe sets {name}")).to_string();
        let (number, commit) = (pin("EMBRA_LLAMA_CPP_VERSION"), pin("EMBRA_LLAMA_CPP_COMMIT"));
        assert!(number.starts_with(|c: char| c.is_ascii_digit()), "the version starts with a digit, as the build directory's name must: {number}");
        assert!(commit.len() == 40 && commit.bytes().all(|b| b.is_ascii_hexdigit()), "the commit the build was made from: {commit}");
        assert!(code.contains("\t-DLLAMA_BUILD_NUMBER=$(EMBRA_LLAMA_CPP_VERSION) \\\n\t-DLLAMA_BUILD_COMMIT=$(EMBRA_LLAMA_CPP_COMMIT) \\\n"), "the build is handed its number and its commit");
        assert!(code.contains("EMBRA_LLAMA_CPP_PRE_CONFIGURE_HOOKS += EMBRA_LLAMA_CPP_IDENTITY\n"), "and stops at an archive that was not made from that commit");
        assert!(code.contains("EMBRA_LLAMA_CPP_CUDA_ARCHITECTURES = 75-virtual;80-virtual;86-real;89-real;90-virtual;120a-real$(if $(BR2_aarch64),;121a-real)\n"), "the CUDA architectures, GB10's on aarch64 alone");
        // CUDA's table.
        let cuda = read("buildroot/package/embra-cuda/embra-cuda.mk");
        let line = |name: &str| cuda.lines().find_map(|l| l.strip_prefix(&format!("{name} = "))).unwrap_or_else(|| panic!("the CUDA recipe sets {name}")).to_string();
        assert_eq!(line("embra_cuda_platform"), "linux-$(if $(filter aarch64,$(1)),sbsa,$(1))");
        assert_eq!(line("EMBRA_CUDA_IMAGE_PLATFORM"), "$(call embra_cuda_platform,$(call qstrip,$(BR2_ARCH)))");
        assert_eq!(line("EMBRA_CUDA_HOST_PLATFORM"), "$(call embra_cuda_platform,$(HOSTARCH))");
        assert_eq!(line("embra_cuda_name"), "$(if $(filter aarch64,$(1)),sbsa,$(1))-linux");
        assert_eq!(line("EMBRA_CUDA_TARGET_NAME"), "$(call embra_cuda_name,$(call qstrip,$(BR2_ARCH)))");
        assert_eq!(line("EMBRA_CUDA_HOST_NAME"), "$(call embra_cuda_name,$(HOSTARCH))");
        // CMake asks nvcc for the toolkit's directories before nvcc has the image's compiler, and nvcc answers
        // with the build host's name: that name is a link to the image's directory, where the two differ.
        assert!(
            cuda.contains("\t$(if $(filter-out $(EMBRA_CUDA_TARGET_NAME),$(EMBRA_CUDA_HOST_NAME)),ln -sfn $(EMBRA_CUDA_TARGET_NAME) $(HOST_EMBRA_CUDA_ROOT)/targets/$(EMBRA_CUDA_HOST_NAME))\nendef\n"),
            "the build host's name under targets/ is a link to the image's directory where the two differ"
        );
        assert!(cuda.contains("HOST_EMBRA_CUDA_TARGET_DIR = $(HOST_EMBRA_CUDA_ROOT)/targets/$(EMBRA_CUDA_TARGET_NAME)\n"), "the image's files go under the image's name");
        // The parts of a list: the words `<part>:<version>` on the lines after its name.
        let parts = |list: &str| -> Vec<(String, String)> {
            let at = cuda.find(&format!("\n{list} = \\\n")).unwrap_or_else(|| panic!("the CUDA recipe has the list {list}"));
            cuda[at + 1..].lines().skip(1).take_while(|l| l.starts_with('\t')).filter_map(|l| l.trim().trim_end_matches('\\').trim().split_once(':').map(|(p, v)| (p.to_string(), v.to_string()))).collect()
        };
        let (image, compiler, target) = (parts("EMBRA_CUDA_IMAGE_PARTS"), parts("EMBRA_CUDA_COMPILER_PARTS"), parts("EMBRA_CUDA_TARGET_PARTS"));
        let names = |list: &[(String, String)]| list.iter().map(|(p, _)| p.clone()).collect::<Vec<_>>();
        assert_eq!(names(&target), ["cuda_cudart", "libcublas"], "what the image carries");
        assert_eq!(names(&image), ["cuda_crt", "cccl", "cuda_nvml_dev"], "the image platform's other parts (the list begins with the image's own)");
        assert!(cuda.contains("\nEMBRA_CUDA_IMAGE_PARTS = \\\n\t$(EMBRA_CUDA_TARGET_PARTS) \\\n"), "the image platform's parts begin with the image's own");
        assert_eq!(names(&compiler), ["cuda_nvcc", "libnvvm"], "the build host's parts");
        assert!(cuda.contains("\t$(call embra_cuda_unpack,$(EMBRA_CUDA_IMAGE_PARTS),$(EMBRA_CUDA_IMAGE_PLATFORM))\n\t$(call embra_cuda_unpack,$(EMBRA_CUDA_COMPILER_PARTS),$(EMBRA_CUDA_HOST_PLATFORM))\n"), "each list is unpacked from its own platform's archives");
        let hashes = read("buildroot/package/embra-cuda/embra-cuda.hash");
        let mut pinned = 0;
        for (part, version) in target.iter().chain(&image).chain(&compiler) {
            for platform in ["linux-x86_64", "linux-sbsa"] {
                let archive = format!("{part}-{platform}-{version}-archive.tar.xz");
                let lines: Vec<&str> = hashes.lines().filter(|l| l.ends_with(&format!("  {archive}"))).collect();
                assert_eq!(lines.len(), 1, "one sha256 line for {archive}");
                let hash = lines[0].strip_prefix("sha256  ").and_then(|l| l.split("  ").next()).unwrap_or("");
                assert!(hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()), "{archive}: {hash:?}");
                pinned += 1;
            }
        }
        assert_eq!(pinned, 14, "seven parts, two platforms");
        let kconfig = read("buildroot/package/embra-cuda/Config.in");
        assert!(kconfig.lines().any(|l| l.trim() == "depends on BR2_x86_64 || BR2_aarch64"), "either image");
        assert!(kconfig.lines().any(|l| l.trim() == r#"depends on BR2_HOSTARCH = "x86_64" || (BR2_HOSTARCH = "aarch64" && BR2_aarch64)"#), "an x86_64 host for either image, an aarch64 host for the aarch64 one");
        for arch in ["x86_64", "aarch64"] {
            assert!(read(&format!("buildroot/configs/embraos_{arch}_defconfig")).lines().any(|l| l == "BR2_PACKAGE_EMBRA_CUDA=y"), "{arch}'s defconfig asks for CUDA");
        }
    }

    /// `assert_model_server_gpu_backends` (scripts/lib/image-common.sh), run
    /// on a stand-in root filesystem for each image and each build host: the
    /// Vulkan backend is wanted everywhere; with CUDA in the configuration
    /// its backend, its three libraries and its licence are wanted; without
    /// it an image is refused on a build host that has a CUDA compiler for
    /// it, and said to have no CUDA backend on one that has none.
    #[cfg(unix)]
    #[test]
    fn the_image_check_wants_the_model_servers_gpu_backends_where_the_build_host_can_make_them() {
        use std::process::Command;
        const SHELL: &str = r#"set -euo pipefail; BUILDROOT_DIR="$2"; source "$1"; assert_model_server_gpu_backends "$3" "$4" "$5"; echo "backends: $MODEL_SERVER_GPU_BACKENDS""#;
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let library = repo.join("scripts/lib/image-common.sh");
        let root = std::env::temp_dir().join(format!("embra-gpu-backends-{}", std::process::id()));
        let (br, tgt) = (root.join("br"), root.join("target"));
        let write = |path: &Path, text: &str| {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        let tree = |cuda: bool| {
            let _ = std::fs::remove_dir_all(&root);
            write(&br.join(".config"), if cuda { "BR2_PACKAGE_EMBRA_LLAMA_CPP=y\nBR2_PACKAGE_EMBRA_CUDA=y\n" } else { "BR2_PACKAGE_EMBRA_LLAMA_CPP=y\n# BR2_PACKAGE_EMBRA_CUDA is not set\n" });
            write(&br.join("output/images/embraos.img"), "the image this build wrote");
            write(&tgt.join("usr/lib/llama-cpp/libggml-vulkan.so"), "");
            if cuda {
                write(&tgt.join("usr/lib/llama-cpp/libggml-cuda.so"), "");
                for lib in ["libcudart.so.13", "libcublas.so.13", "libcublasLt.so.13"] {
                    write(&tgt.join("usr/lib").join(lib), "");
                }
                write(&tgt.join("usr/share/licenses/cuda/LICENSE"), "License Agreement for NVIDIA Software Development Kits\n");
            }
        };
        let run = |triple: &str, host: &str| {
            let out = Command::new("bash").current_dir(&repo).arg("-c").arg(SHELL).arg("bash").arg(&library).arg(&br).arg(&tgt).arg(triple).arg(host).output().unwrap();
            (out.status.success(), format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr)))
        };
        const X86: &str = "x86_64-unknown-linux-gnu";
        const ARM: &str = "aarch64-unknown-linux-gnu";
        // With CUDA in the configuration: both backends, whatever the image and the host.
        for (triple, host) in [(X86, "x86_64"), (ARM, "x86_64"), (ARM, "aarch64")] {
            tree(true);
            let (ok, said) = run(triple, host);
            assert!(ok && said.contains("backends: vulkan cuda"), "{triple} on {host}: {said}");
            let missing: [(&str, &str); 5] = [
                ("usr/lib/llama-cpp/libggml-vulkan.so", "lacks libggml-vulkan.so"),
                ("usr/lib/llama-cpp/libggml-cuda.so", "lacks libggml-cuda.so"),
                ("usr/lib/libcublasLt.so.13", "/usr/lib/libcublasLt.so.* is not in the rootfs"),
                ("usr/lib/libcudart.so.13", "/usr/lib/libcudart.so.* is not in the rootfs"),
                ("usr/share/licenses/cuda/LICENSE", "NVIDIA's licence travels with CUDA's libraries"),
            ];
            for (file, why) in missing {
                tree(true);
                std::fs::remove_file(tgt.join(file)).unwrap();
                let (ok, said) = run(triple, host);
                assert!(!ok && said.contains(why), "{triple} on {host} without {file}: {said}");
            }
        }
        // Without it: refused where NVIDIA has a compiler for the image on this host.
        for (triple, host) in [(X86, "x86_64"), (ARM, "x86_64"), (ARM, "aarch64")] {
            tree(false);
            let (ok, said) = run(triple, host);
            assert!(!ok && said.contains("the image is built without CUDA's backend"), "{triple} on {host}: {said}");
        }
        // And said, with the Vulkan backend still wanted, where it has none.
        for (triple, host, image) in [(X86, "aarch64", "x86_64"), (X86, "riscv64", "x86_64"), (ARM, "riscv64", "aarch64")] {
            tree(false);
            let (ok, said) = run(triple, host);
            assert!(ok && said.contains("backends: vulkan\n"), "{triple} on {host}: {said}");
            assert!(said.contains(&format!("no CUDA backend: NVIDIA has no CUDA compiler that runs on this build host ({host}) and builds for this image ({image})")), "{said}");
            std::fs::remove_file(tgt.join("usr/lib/llama-cpp/libggml-vulkan.so")).unwrap();
            let (ok, said) = run(triple, host);
            assert!(!ok && said.contains("lacks libggml-vulkan.so"), "{triple} on {host}: {said}");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    /// `clean_packages_that_name_the_builder` (scripts/lib/image-common.sh)
    /// on a stand-in Buildroot directory whose last build stopped inside
    /// make: WebKit's library in the target directory is unstripped and names
    /// the toolchain's own build in its symbols. Where the configuration
    /// strips, the file is judged through the toolchain's strip and no
    /// package is cleaned; a file that names the builder in what the image
    /// carries is cleaned; a configuration that does not strip is read as it
    /// lies.
    #[cfg(unix)]
    #[test]
    fn a_build_that_stopped_leaves_no_package_to_build_again() {
        use std::os::unix::fs::PermissionsExt;
        use std::process::Command;
        const SHELL: &str = r#"set -euo pipefail; BUILDROOT_DIR="$2"; source "$1"; clean_buildroot_package() { echo "cleaned: $2"; }; clean_packages_that_name_the_builder "$BUILDROOT_DIR""#;
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..").canonicalize().unwrap();
        let library = repo.join("scripts/lib/image-common.sh");
        let root = std::env::temp_dir().join(format!("embra-stopped-build-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (br, home) = (root.join("br"), root.join("home/ann"));
        let webkit = br.join("output/target/usr/lib/libWPEWebKit-2.0.so.1.6.10");
        let strip = br.join("output/host/bin/aarch64-buildroot-linux-gnu-strip");
        for dir in [webkit.parent().unwrap(), strip.parent().unwrap(), home.as_path()] {
            std::fs::create_dir_all(dir).unwrap();
        }
        std::fs::write(&strip, "#!/bin/sh\n[ \"$1 $2 $3\" = \"--remove-section=.comment --remove-section=.note -o\" ] && [ $# = 5 ] || exit 2\nsed '/^SYMBOLS$/,$d' \"$5\" > \"$4\"\n").unwrap();
        std::fs::set_permissions(&strip, std::fs::Permissions::from_mode(0o755)).unwrap();
        let h = home.to_str().unwrap();
        let run = || {
            let out = Command::new("bash").current_dir(&repo).env("HOME", h).arg("-c").arg(SHELL).arg("bash").arg(&library).arg(&br).output().unwrap();
            (out.status.success(), format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr)))
        };
        const STRIPS: &str = "BR2_aarch64=y\nBR2_STRIP_strip=y\n";
        // What the stopped build left: the stand-in in the code, the toolchain's build in the symbols.
        let unstripped = format!("\u{7f}ELF\0/buildroot/build/wpewebkit-2.50.5/Source/x.cpp\0\nSYMBOLS\n{h}/embraOS/buildroot-src/output/build/host-gcc-final-14.3.0/build/aarch64-buildroot-linux-gnu/libgcc\0\n");
        std::fs::write(&webkit, &unstripped).unwrap();
        std::fs::write(br.join(".config"), STRIPS).unwrap();
        assert_eq!(run(), (true, String::new()), "nothing is cleaned");
        // A configuration that leaves the image's files unstripped is read as it lies.
        std::fs::write(br.join(".config"), "BR2_aarch64=y\n# BR2_STRIP_strip is not set\n").unwrap();
        let (ok, said) = run();
        assert!(ok && said == "build paths: wpewebkit was built with this host's directory in it; the package builds again from its tarball\ncleaned: wpewebkit\n", "{said}");
        // A package built before the stand-in is cleaned, as before.
        std::fs::write(br.join(".config"), STRIPS).unwrap();
        std::fs::write(&webkit, format!("\u{7f}ELF\0{h}/embraOS/buildroot-src/output/build/wpewebkit-2.50.5/Source/x.cpp\0\nSYMBOLS\nx\n")).unwrap();
        let (ok, said) = run();
        assert!(ok && said.ends_with("cleaned: wpewebkit\n"), "{said}");
        // Without the toolchain's strip (a host directory that is gone) the file is read as it lies.
        std::fs::write(&webkit, &unstripped).unwrap();
        std::fs::remove_file(&strip).unwrap();
        let (ok, said) = run();
        assert!(ok && said.ends_with("cleaned: wpewebkit\n"), "{said}");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// NVIDIA's driver is packaged for each architecture whose defconfig asks
    /// for it. Kconfig drops a symbol whose `depends on` does not hold without
    /// a word, so the recipe's own condition names the architecture; the
    /// installer is the image's architecture's, by Buildroot's own name for
    /// it and never by a literal; the hash file has the published sha256 of
    /// each installer at the recipe's version; the modules are built again
    /// after the kernel on each (`MODULES_AFTER_KERNEL`); and the one library
    /// NVIDIA's EGL loads on aarch64 alone is installed there and held by the
    /// image check there.
    #[test]
    fn nvidias_driver_is_packaged_for_each_architecture_that_asks_for_it() {
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let read = |rel: &str| std::fs::read_to_string(repo.join(rel)).unwrap_or_else(|e| panic!("{rel}: {e}"));
        let recipe = read("buildroot/package/embra-nvidia/embra-nvidia.mk");
        let version = recipe.lines().find_map(|l| l.strip_prefix("EMBRA_NVIDIA_VERSION = ")).expect("the recipe's version line").trim();
        let line = |name: &str| recipe.lines().find_map(|l| l.strip_prefix(&format!("{name} = "))).unwrap_or_else(|| panic!("the recipe sets {name}")).to_string();
        assert_eq!(line("EMBRA_NVIDIA_ARCH"), "$(call qstrip,$(BR2_ARCH))", "the installer's architecture is Buildroot's own name for the image's");
        assert_eq!(line("EMBRA_NVIDIA_SITE"), "https://download.nvidia.com/XFree86/Linux-$(EMBRA_NVIDIA_ARCH)/$(EMBRA_NVIDIA_VERSION)");
        assert_eq!(line("EMBRA_NVIDIA_SOURCE"), "NVIDIA-Linux-$(EMBRA_NVIDIA_ARCH)-$(EMBRA_NVIDIA_VERSION).run");
        let condition = read("buildroot/package/embra-nvidia/Config.in").lines().find_map(|l| l.trim().strip_prefix("depends on BR2_").filter(|rest| rest.contains("x86_64") || rest.contains("aarch64")).map(str::to_string)).expect("the recipe's condition on the architecture");
        let hashes = read("buildroot/package/embra-nvidia/embra-nvidia.hash");
        let script = read("scripts/build-image.sh");
        let after_kernel: Vec<&str> = script.lines().filter_map(|l| l.trim_start().strip_prefix("MODULES_AFTER_KERNEL=\"")).filter_map(|l| l.strip_suffix('"')).collect();
        assert_eq!(after_kernel.len(), 2, "a list a row of the table");
        let mut asking = 0;
        for (arch, after) in ["x86_64", "aarch64"].iter().zip(&after_kernel) {
            if !read(&format!("buildroot/configs/embraos_{arch}_defconfig")).lines().any(|l| l == "BR2_PACKAGE_EMBRA_NVIDIA=y") {
                assert!(!after.split(' ').any(|p| p == "embra-nvidia"), "{arch} does not ask for the driver and builds its modules after the kernel");
                continue;
            }
            asking += 1;
            assert!(format!("BR2_{condition}").split(" || ").any(|c| c == format!("BR2_{arch}")), "Config.in lets {arch} have the package: depends on BR2_{condition}");
            let installer = format!("NVIDIA-Linux-{arch}-{version}.run");
            let pinned = hashes.lines().filter(|l| l.starts_with("sha256  ") && l.ends_with(&format!("  {installer}"))).count();
            assert_eq!(pinned, 1, "the hash file has one sha256 line for {installer}");
            assert!(after.split(' ').any(|p| p == "embra-nvidia"), "{arch}: NVIDIA's modules are built again after the kernel");
        }
        assert_eq!(asking, 2, "both images carry NVIDIA's driver");
        // The library of the aarch64 driver alone: installed there, held there.
        assert_eq!(line("EMBRA_NVIDIA_LIBS_AARCH64"), "libnvidia-rmapi-tegra.so.$(EMBRA_NVIDIA_VERSION):");
        assert!(recipe.contains("\n\t$(if $(BR2_aarch64),$(EMBRA_NVIDIA_LIBS_AARCH64)) \\\n"), "the list takes it on aarch64 alone");
        assert!(read("scripts/lib/image-common.sh").contains("        libs=\"$libs libnvidia-rmapi-tegra.so.$version\"\n"), "the image check holds the aarch64 image to it");
    }

    /// AMD's microcode comes from the linux-firmware release
    /// `buildroot/package/embra-amd-microcode` pins (Buildroot's own release
    /// has none for most of AMD's newer processors). `assert_amd_microcode`
    /// (scripts/lib/image-common.sh), run on a stand-in root filesystem and a
    /// hash file of the recipe's form: the pinned files under that release's
    /// licence text pass; a file of another release, a file missing, a file
    /// left beside the pinned ones, another licence text or none, a hash
    /// file without microcode and no hash file each stop the image and
    /// remove it. The recipe's hash file is of the form the check reads and
    /// names what the recipe installs, the recipe writes the directory
    /// whole, post_build.sh wants the licence, and `assert_boot_initrds`
    /// holds the directory to the recipe before it compares the microcode
    /// archive with it.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_build_holds_amds_microcode_to_the_release_its_recipe_pins() {
        use std::path::PathBuf;
        use std::process::Command;
        const SHELL: &str = r#"set -euo pipefail; BUILDROOT_DIR="$2"; source "$1"; AMD_MICROCODE_PINS="$3"; assert_amd_microcode "$4""#;
        const LICENCE: &str = "LICENSE.amd-ucode";
        const TERMS: &str = "Copyright (C) 2010-2025 Advanced Micro Devices, Inc., All rights reserved.\n";
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let read = |rel: &str| std::fs::read_to_string(repo.join(rel)).unwrap_or_else(|e| panic!("{rel}: {e}"));

        // The recipe's hash file: one `sha256  <hash>  <name>` line a file,
        // the names the ones the recipe installs in the directory, and the
        // licence text.
        let recipe = read("buildroot/package/embra-amd-microcode/embra-amd-microcode.mk");
        let hashes = read("buildroot/package/embra-amd-microcode/embra-amd-microcode.hash");
        let mut named: Vec<&str> = hashes
            .lines()
            .filter(|l| !l.starts_with('#') && !l.is_empty())
            .map(|l| {
                let fields: Vec<&str> = l.split("  ").collect();
                assert!(
                    fields.len() == 3 && fields[0] == "sha256" && fields[1].len() == 64 && fields[1].bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
                    "a line of the form the check reads: {l}"
                );
                fields[2]
            })
            .collect();
        let mut installed: Vec<&str> = recipe.split("\nEMBRA_AMD_MICROCODE_FILES = \\\n").nth(1).expect("the recipe lists its files").lines().map_while(|l| l.strip_prefix('\t')).map(|l| l.trim_end_matches(" \\")).collect();
        assert!(installed.iter().filter(|f| f.starts_with("microcode_amd") && f.ends_with(".bin")).count() >= 6, "the release's microcode files: {installed:?}");
        installed.push(LICENCE);
        named.sort_unstable();
        installed.sort_unstable();
        assert_eq!(named, installed, "the hash file names each file the recipe installs and the licence text");
        assert!(recipe.contains("\n\trm -rf $(TARGET_DIR)/lib/firmware/amd-ucode\n"), "the recipe writes the directory whole");
        assert!(recipe.contains("\t$(INSTALL) -D -m 0644 $(@D)/LICENSE.amd-ucode \\\n\t\t$(TARGET_DIR)/usr/share/licenses/amd-microcode/LICENSE.amd-ucode\n"), "the recipe installs the release's licence text where the check reads it");
        assert!(
            read("buildroot/board/embraos/post_build.sh").contains("[ -s \"${TARGET_DIR}/usr/share/licenses/amd-microcode/LICENSE.amd-ucode\" ] || "),
            "post_build.sh stops on a target without AMD's licence text"
        );
        let library = read("scripts/lib/image-common.sh");
        assert!(
            library.contains("\nAMD_MICROCODE_PINS=\"$(cd \"$(dirname \"${BASH_SOURCE[0]}\")/../..\" && pwd)/buildroot/package/embra-amd-microcode/embra-amd-microcode.hash\"\n"),
            "the check reads the recipe's hash file"
        );
        let initrds = library.split("\nassert_boot_initrds() {\n").nth(1).and_then(|s| s.split("\n}\n").next()).expect("assert_boot_initrds is in the library");
        let call = initrds.find("\n        assert_amd_microcode \"$tgt\"\n");
        let compare = initrds.find("\n        cat \"$tgt\"/lib/firmware/amd-ucode/microcode_amd*.bin | cmp -s - \"$tmp/kernel/x86/microcode/AuthenticAMD.bin\"");
        assert!(matches!((call, compare), (Some(c), Some(m)) if c < m), "assert_boot_initrds holds the directory to the recipe, then compares the archive with it");

        // The check, on a stand-in root filesystem.
        let root = std::env::temp_dir().join(format!("embra-amd-microcode-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (br, tgt) = (root.join("br"), root.join("target"));
        let image = br.join("output/images/embraos.img");
        let dir = tgt.join("lib/firmware/amd-ucode");
        let terms = tgt.join("usr/share/licenses/amd-microcode").join(LICENCE);
        let write = |path: &Path, bytes: &[u8]| {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, bytes).unwrap();
        };
        let release = ["microcode_amd.bin", "microcode_amd.bin.asc", "microcode_amd_fam1ah.bin", "microcode_amd_fam1ah.bin.asc", "README"];
        let tree = || {
            let _ = std::fs::remove_dir_all(&tgt);
            for name in release {
                write(&dir.join(name), format!("{name} of the pinned release").as_bytes());
            }
            write(&terms, TERMS.as_bytes());
        };
        let sha256 = |path: &Path| {
            let out = Command::new("sha256sum").arg(path).output().expect("sha256sum runs");
            String::from_utf8_lossy(&out.stdout)[..64].to_owned()
        };
        // A hash file of the recipe's form for the stand-in tree's files.
        let pins = |name: &str, files: &[&str]| -> PathBuf {
            let mut lines = String::from("# Locally computed from a stand-in release.\n");
            for file in files {
                let path = if *file == LICENCE { terms.clone() } else { dir.join(file) };
                lines += &format!("sha256  {}  {file}\n", sha256(&path));
            }
            let path = root.join(name);
            std::fs::write(&path, lines).unwrap();
            path
        };
        let check = |hashes: &Path| {
            write(&image, b"");
            let out = Command::new("bash").arg("-c").arg(SHELL).arg("bash").arg(repo.join("scripts/lib/image-common.sh")).arg(&br).arg(hashes).arg(&tgt).output().expect("bash runs the check");
            (out.status.code(), String::from_utf8_lossy(&out.stdout).into_owned(), String::from_utf8_lossy(&out.stderr).into_owned(), image.exists())
        };
        tree();
        let mut all = release.to_vec();
        all.push(LICENCE);
        let pinned = pins("pinned.hash", &all);
        let (code, out, err, kept) = check(&pinned);
        assert_eq!((code, err.as_str(), kept), (Some(0), "", true), "{out}");
        assert!(out.contains("microcode: /lib/firmware/amd-ucode holds the 5 files buildroot/package/embra-amd-microcode pins, 2 of them microcode, under that release's licence text"), "{out}");

        let without_microcode = pins("without-microcode.hash", &["README", LICENCE]);
        let refused: [(&str, &Path, &dyn Fn()); 8] = [
            // A file of Buildroot's own release in place of the pinned one.
            ("/lib/firmware/amd-ucode/microcode_amd_fam1ah.bin is not the file buildroot/package/embra-amd-microcode pins", &pinned, &|| write(&dir.join("microcode_amd_fam1ah.bin"), b"the release Buildroot carries")),
            ("/lib/firmware/amd-ucode/README is not the file buildroot/package/embra-amd-microcode pins (its sha256 is none: the file is absent)", &pinned, &|| std::fs::remove_file(dir.join("README")).unwrap()),
            // A file the pinned release does not have, left in the directory.
            ("/lib/firmware/amd-ucode/microcode_amd_fam19h.bin is no file of the release", &pinned, &|| write(&dir.join("microcode_amd_fam19h.bin"), b"left by another release")),
            ("/lib/firmware/amd-ucode/.microcode_amd_fam1ah.bin.partial is no file of the release", &pinned, &|| write(&dir.join(".microcode_amd_fam1ah.bin.partial"), b"half a file")),
            ("AMD's licence text on the rootfs", &pinned, &|| write(&terms, b"Copyright (C) 2010-2022 Advanced Micro Devices, Inc., All rights reserved.\n")),
            ("AMD's licence text on the rootfs", &pinned, &|| std::fs::remove_file(&terms).unwrap()),
            ("names no microcode file", &without_microcode, &|| ()),
            ("AMD's microcode has no hash file", Path::new("/nonexistent/embra-amd-microcode.hash"), &|| ()),
        ];
        for (reason, hashes, change) in refused {
            tree();
            change();
            let (code, out, err, kept) = check(hashes);
            assert!(code == Some(1) && !kept && err.contains(reason), "status {code:?}, the image kept: {kept}, looked for: {reason}\n{out}\n{err}");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A recipe of this tree that is built from a download (it has a hash
    /// file) builds again from its source when the recipe changes: it is in
    /// the cleaning list of each architecture whose defconfig selects it, or,
    /// selected by another package alone, in a list beside the package that
    /// is built with it. Buildroot rebuilds nothing whose options changed.
    #[test]
    fn every_recipe_built_from_a_download_is_in_a_cleaning_list() {
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let read = |rel: &str| std::fs::read_to_string(repo.join(rel)).unwrap_or_else(|e| panic!("{rel}: {e}"));
        let script = read("scripts/build-image.sh");
        let lists: Vec<Vec<String>> = script.lines().filter_map(|l| l.trim_start().strip_prefix("RECIPES_CLEANED=\"")).filter_map(|l| l.strip_suffix('"')).map(|l| l.split(' ').map(String::from).collect()).collect();
        assert_eq!(lists.len(), 2, "a list a row of the table");
        assert!(script.contains("\nfor recipe in $RECIPES_CLEANED; do\n") && script.contains("\n    clean_package_with_changed_recipe \"$BUILDROOT_DIR\" ${recipe//:/ }\n"), "the lists are what the build cleans");
        let mut with_a_hash = 0;
        for entry in std::fs::read_dir(repo.join("buildroot/package")).unwrap().flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !entry.path().join(format!("{name}.hash")).exists() {
                continue;
            }
            with_a_hash += 1;
            let symbol = format!("BR2_PACKAGE_{}=y", name.to_uppercase().replace('-', "_"));
            let in_list = |list: &[String]| list.iter().any(|item| item.split(':').next() == Some(name.as_str()));
            let mut selected = 0;
            for (arch, list) in ["x86_64", "aarch64"].iter().zip(&lists) {
                if read(&format!("buildroot/configs/embraos_{arch}_defconfig")).lines().any(|l| l == symbol) {
                    selected += 1;
                    assert!(in_list(list), "{name} has a hash file and {arch}'s defconfig selects it: it is in {arch}'s RECIPES_CLEANED");
                } else {
                    assert!(!in_list(list) || lists.iter().any(|l| l.iter().any(|item| item.starts_with(&format!("{name}:")))), "{name} is in {arch}'s list and its defconfig does not select it");
                }
            }
            if selected == 0 {
                assert!(lists.iter().any(|list| list.iter().any(|item| item.starts_with(&format!("{name}:")))), "{name} is selected by another package alone: it is listed with the package built with it (`{name}:<package>`)");
            }
        }
        assert!(with_a_hash >= 5, "the recipes with a hash file were found: {with_a_hash}");
        // Every name in a list is a recipe of the tree.
        for item in lists.iter().flatten() {
            for name in item.split(':') {
                assert!(repo.join("buildroot/package").join(name).is_dir(), "{name} is in a cleaning list and is no recipe");
            }
        }
    }

    /// Every script a page of the manual, the README, the seed packs or
    /// another script names under scripts/ is a file of the tree.
    #[test]
    fn every_script_a_page_names_exists() {
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let mut files = vec![repo.join("README.md"), repo.join("CONTRIBUTING.md"), repo.join("Imported_CAs/README.md"), repo.join("Imported_Intelligence/README.md"), repo.join(".gitlab-ci.yml")];
        let mut walk = vec![repo.join("docs"), repo.join("Seed_Knowledge"), repo.join("scripts"), repo.join("buildroot/board/embraos")];
        while let Some(dir) = walk.pop() {
            for entry in std::fs::read_dir(&dir).unwrap_or_else(|e| panic!("{}: {e}", dir.display())).flatten() {
                let path = entry.path();
                if path.is_dir() {
                    walk.push(path);
                } else if path.extension().is_some_and(|e| e == "md" || e == "json" || e == "sh" || e == "in" || e == "py") {
                    files.push(path);
                }
            }
        }
        let (mut named, mut missing) = (0, Vec::new());
        for file in files {
            // The change log names what a release had.
            if file.ends_with("docs/CHANGE-LOG.md") {
                continue;
            }
            let Ok(text) = std::fs::read_to_string(&file) else { continue };
            for (at, _) in text.match_indices("scripts/") {
                let name: String = text[at..].chars().take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '-' | '_' | '.')).collect();
                let name = name.trim_end_matches('.');
                if !(name.ends_with(".sh") || name.ends_with(".py")) || text[..at].ends_with(|c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
                    continue;
                }
                named += 1;
                if !repo.join(name).is_file() {
                    missing.push(format!("{}: {name}", file.strip_prefix(&repo).unwrap_or(&file).display()));
                }
            }
        }
        assert!(named > 100, "the pages and scripts were read: {named} names");
        assert!(missing.is_empty(), "scripts that are named and are not in the tree:\n{}", missing.join("\n"));
    }

    /// The guides and the architecture figure name the Buildroot release the
    /// scripts pin, and the kernel's line: a bump changes them with it.
    #[test]
    fn the_pages_name_the_buildroot_and_the_kernel_the_scripts_pin() {
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let read = |rel: &str| std::fs::read_to_string(repo.join(rel)).unwrap_or_else(|e| panic!("{rel}: {e}"));
        let pin = |file: &str, name: &str| {
            let text = read(file);
            let value = text.lines().find_map(|line| line.trim_start().strip_prefix(name)?.strip_prefix('=')).unwrap_or_else(|| panic!("{file}: {name}"));
            // A knob's default stands behind `:-`.
            value.trim_matches('"').rsplit(":-").next().unwrap().trim_end_matches('}').to_string()
        };
        let buildroot = pin("scripts/lib/buildroot-tree.sh", "BUILDROOT_PINNED_VERSION");
        let kernel = pin("scripts/lib/image-common.sh", "LINUX_KERNEL_VERSION");
        assert!(buildroot.split('.').count() == 3 && kernel.split('.').count() == 3, "{buildroot} {kernel}");
        let series = |version: &str| version.rsplit_once('.').unwrap().0.to_string();
        for page in ["docs/BUILD/QUICK-START.md", "docs/BUILD/AARCH64-BUILD.md", "docs/BUILD/INTEL-MAC-BUILD.md", "assets/system-architecture.py", "assets/system-architecture.svg"] {
            let text = read(page);
            assert!(text.contains(&buildroot), "{page} does not name Buildroot {buildroot}");
            // A point release of the same series stands nowhere but as the pinned one.
            let series = format!("{}.", series(&buildroot));
            for (at, _) in text.match_indices(&series) {
                let named: String = text[at..].chars().take_while(|c| c.is_ascii_digit() || *c == '.').collect();
                let named = named.trim_end_matches('.');
                assert!(named == buildroot || format!("{named}.") == series, "{page} names Buildroot {named}, and the scripts pin {buildroot}");
            }
        }
        let quick = read("docs/BUILD/QUICK-START.md");
        assert!(quick.contains(&format!("`{kernel}`")), "QUICK-START.md does not name the kernel {kernel}");
        for figure in ["assets/system-architecture.py", "assets/system-architecture.svg"] {
            assert!(read(figure).contains(&format!("Linux kernel {} LTS", series(&kernel))), "{figure}: the kernel's line");
        }
    }

    /// The compatibility page says what the tree builds. Every kernel driver
    /// a row of `docs/VALIDATION-STATUS.md` names is, for each architecture
    /// whose cell is not a dash, a line of a fragment that architecture
    /// merges, built in or a module as the row says: the image check then
    /// reads it back at every build (`assert_kernel_fragments_applied`). A
    /// dash stands where no fragment of that architecture names the driver.
    /// NVIDIA's driver is a package, named by the defconfig. A model's
    /// memory is the catalogue's and the disk's size the layout's.
    #[test]
    fn the_compatibility_page_names_what_the_fragments_the_catalogue_and_the_layout_build() {
        use std::collections::HashMap;
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let read = |rel: &str| std::fs::read_to_string(repo.join(rel)).unwrap_or_else(|e| panic!("{rel}: {e}"));
        let page = read("docs/VALIDATION-STATUS.md");
        // A fragment's lines: the symbol, and `y` or `m`.
        let lines = |rel: &str| -> HashMap<String, String> {
            read(rel)
                .lines()
                .filter_map(|line| line.strip_prefix("CONFIG_")?.split_once('='))
                .filter(|(_, value)| matches!(*value, "y" | "m"))
                .map(|(symbol, value)| (symbol.to_string(), value.to_string()))
                .collect()
        };
        let merged = |arch: &str| {
            let mut all = lines("buildroot/board/embraos/linux.fragment");
            all.extend(lines(&format!("buildroot/board/embraos/linux-{arch}.fragment")));
            all
        };
        let fragments = [("x86_64", merged("x86_64")), ("aarch64", merged("aarch64"))];
        // The kernel's symbol for each driver the page names.
        const SYMBOLS: &[(&str, &str)] = &[
            ("nvme", "BLK_DEV_NVME"), ("ahci", "SATA_AHCI"), ("sdhci", "MMC_SDHCI"), ("sdhci-pci", "MMC_SDHCI_PCI"), ("sdhci-acpi", "MMC_SDHCI_ACPI"),
            ("usb-storage", "USB_STORAGE"), ("uas", "USB_UAS"), ("sr_mod", "BLK_DEV_SR"), ("mpt3sas", "SCSI_MPT3SAS"), ("megaraid_sas", "MEGARAID_SAS"),
            ("smartpqi", "SCSI_SMARTPQI"), ("aacraid", "SCSI_AACRAID"), ("hpsa", "SCSI_HPSA"), ("mptspi", "FUSION_SPI"), ("mptsas", "FUSION_SAS"),
            ("vmw_pvscsi", "VMWARE_PVSCSI"), ("virtio_blk", "VIRTIO_BLK"), ("virtio_scsi", "SCSI_VIRTIO"), ("hv_storvsc", "HYPERV_STORAGE"), ("ata_piix", "ATA_PIIX"),
            ("dm-crypt", "DM_CRYPT"), ("vmd", "VMD"), ("mpi3mr", "SCSI_MPI3MR"), ("arcmsr", "SCSI_ARCMSR"), ("ata_generic", "ATA_GENERIC"),
            ("sata_sil24", "SATA_SIL24"), ("sata_sil", "SATA_SIL"), ("sata_nv", "SATA_NV"), ("sata_via", "SATA_VIA"), ("sata_promise", "SATA_PROMISE"),
            ("e1000", "E1000"), ("e1000e", "E1000E"), ("igb", "IGB"), ("igc", "IGC"), ("ixgbe", "IXGBE"), ("i40e", "I40E"), ("ice", "ICE"),
            ("r8169", "R8169"), ("8139cp", "8139CP"), ("tg3", "TIGON3"), ("bnx2", "BNX2"), ("bnx2x", "BNX2X"), ("bnxt_en", "BNXT"),
            ("mlx4_en", "MLX4_EN"), ("mlx5_core", "MLX5_CORE"), ("atlantic", "AQTION"), ("alx", "ALX"), ("r8152", "USB_RTL8152"),
            ("ax88179_178a", "USB_NET_AX88179_178A"), ("asix", "USB_NET_AX8817X"), ("cdc_ether", "USB_NET_CDCETHER"), ("cdc_ncm", "USB_NET_CDC_NCM"),
            ("virtio_net", "VIRTIO_NET"), ("vmxnet3", "VMXNET3"), ("hv_netvsc", "HYPERV_NET"),
            ("qede", "QEDE"), ("cxgb4", "CHELSIO_T4"), ("cdc_eem", "USB_NET_CDC_EEM"), ("rndis_host", "USB_NET_RNDIS_HOST"),
            ("iwlwifi", "IWLWIFI"), ("mt7921e", "MT7921E"), ("mt7921u", "MT7921U"), ("mt7921s", "MT7921S"), ("mt7925e", "MT7925E"), ("mt7925u", "MT7925U"),
            ("mt7615e", "MT7615E"), ("mt7663u", "MT7663U"), ("mt76x0u", "MT76x0U"), ("mt76x0e", "MT76x0E"), ("mt76x2u", "MT76x2U"), ("mt76x2e", "MT76x2E"),
            ("mt7601u", "MT7601U"), ("rt2800usb", "RT2800USB"), ("rt2800pci", "RT2800PCI"), ("rtw88", "RTW88"), ("rtw89", "RTW89"), ("rtl8xxxu", "RTL8XXXU"),
            ("rtlwifi", "RTL_CARDS"), ("ath9k", "ATH9K"), ("ath9k_htc", "ATH9K_HTC"), ("ath10k_pci", "ATH10K_PCI"), ("ath11k_pci", "ATH11K_PCI"),
            ("ath12k", "ATH12K"), ("brcmfmac", "BRCMFMAC"),
            ("i915", "DRM_I915"), ("xe", "DRM_XE"), ("amdgpu", "DRM_AMDGPU"), ("radeon", "DRM_RADEON"), ("ast", "DRM_AST"), ("mgag200", "DRM_MGAG200"),
            ("vmwgfx", "DRM_VMWGFX"), ("virtio_gpu", "DRM_VIRTIO_GPU"), ("bochs", "DRM_BOCHS"), ("hyperv_drm", "DRM_HYPERV"), ("simpledrm", "DRM_SIMPLEDRM"),
            ("usbhid", "USB_HID"), ("hid-generic", "HID_GENERIC"), ("i8042", "SERIO_I8042"), ("atkbd", "KEYBOARD_ATKBD"), ("psmouse", "MOUSE_PS2"),
            ("i2c-hid-acpi", "I2C_HID_ACPI"), ("rmi_smbus", "RMI4_SMB"), ("hid-multitouch", "HID_MULTITOUCH"), ("hyperv-keyboard", "HYPERV_KEYBOARD"),
            ("hid-hyperv", "HID_HYPERV_MOUSE"), ("tpm_tis", "TCG_TIS"), ("tpm_crb", "TCG_CRB"),
            ("hv_balloon", "HYPERV_BALLOON"), ("hv_utils", "HYPERV_UTILS"), ("virtio_input", "VIRTIO_INPUT"), ("thunderbolt", "USB4"),
            ("coretemp", "SENSORS_CORETEMP"), ("x86_pkg_temp_thermal", "X86_PKG_TEMP_THERMAL"), ("k10temp", "SENSORS_K10TEMP"),
        ];
        // The driver tables: their header names the two architectures after
        // the hardware and its driver.
        let mut every_driver_is_a_module = false;
        let mut in_table = false;
        let (mut rows, mut named) = (0, 0);
        for line in page.lines() {
            let cells: Vec<&str> = line.trim().trim_matches('|').split('|').map(str::trim).collect();
            if !line.starts_with('|') {
                in_table = false;
                continue;
            }
            if cells.first() == Some(&"Hardware") {
                assert_eq!(cells.get(2..4), Some(&["x86_64", "aarch64"][..]), "a driver table's columns: {line}");
                (in_table, every_driver_is_a_module) = (true, cells[1].contains("module"));
                continue;
            }
            if !in_table || cells.iter().all(|cell| cell.chars().all(|c| c == '-' || c == ':')) {
                continue;
            }
            rows += 1;
            // A driver is built in unless its row says a module: on both
            // architectures, or on the one it names.
            let module_on = |arch: &str| every_driver_is_a_module || cells[1].contains("(module)") || cells[1].contains(&format!("(a module on {arch})"));
            let drivers: Vec<&str> = cells[1].split('`').skip(1).step_by(2).collect();
            assert!(!drivers.is_empty(), "a row without a driver: {line}");
            for ((arch, fragment), state) in fragments.iter().zip(&cells[2..4]) {
                assert!(matches!(*state, "Validated" | "In the image" | "—"), "a cell is one of the three states: {state:?} in {line}");
                let marked = *state != "—";
                for driver in &drivers {
                    named += 1;
                    if *driver == "nvidia" {
                        let packaged = read(&format!("buildroot/configs/embraos_{arch}_defconfig")).lines().any(|l| l == "BR2_PACKAGE_EMBRA_NVIDIA=y");
                        assert_eq!(marked, packaged, "NVIDIA's driver on {arch}: the page and the defconfig");
                        continue;
                    }
                    let symbol = SYMBOLS.iter().find(|(name, _)| name == driver).unwrap_or_else(|| panic!("the page names `{driver}`, and this guard has no symbol for it")).1;
                    match (marked, fragment.get(symbol).map(String::as_str)) {
                        (true, Some(kind)) => assert_eq!(kind, if module_on(arch) { "m" } else { "y" }, "`{driver}` on {arch}: built in or a module, as its row says"),
                        (true, None) => panic!("`{driver}` is marked for {arch}, and no fragment that architecture merges names CONFIG_{symbol}: the build would not hold it"),
                        (false, Some(_)) => panic!("`{driver}` has a dash for {arch}, and a fragment that architecture merges names CONFIG_{symbol}"),
                        (false, None) => {}
                    }
                }
            }
        }
        assert!(rows >= 72 && named >= 230, "the driver tables were read: {rows} rows, {named} drivers by architecture");

        // A model's memory: loaded at its default window with its image file.
        for model in &crate::native_model::CATALOGUE {
            let row = page.lines().find(|line| line.contains(&format!("(`{}`)", model.id))).unwrap_or_else(|| panic!("no row for {}", model.id));
            let said: String = row.rsplit('|').nth(1).unwrap_or("").chars().filter(char::is_ascii_digit).collect();
            assert_eq!(said, model.loaded_mib(model.default_context, true).to_string(), "{}: {row}", model.id);
        }
        // The disk: the image's size.
        let mib = crate::layout::IMAGE_MIB.to_string();
        let (thousands, units) = mib.split_at(mib.len() - 3);
        assert!(page.contains(&format!("| Disk | {thousands},{units} MiB or more")), "the smallest disk is the image's {mib} MiB");
    }
}
