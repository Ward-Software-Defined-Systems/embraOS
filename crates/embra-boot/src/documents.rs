//! The programs the brain reads a PDF with, and where their licence texts
//! are in the root filesystem. Poppler's three utilities are in the image by
//! the two defconfigs (`BR2_PACKAGE_POPPLER_UTILS`, with openjpeg for the
//! JPEG 2000 pictures of a scanned page); `post_build.sh` removes Poppler's
//! other programs. The brain runs these three by their paths
//! (`embra-brain/src/media/documents/pdf.rs`), never by a name a search path
//! would resolve, and the image check
//! (`scripts/lib/image-common.sh::assert_document_readers`) holds a root
//! filesystem to the same three.

/// Poppler's `pdfinfo`: the page count, the title, a page's size, the
/// protection.
pub const PDFINFO: &str = "/usr/bin/pdfinfo";
/// Poppler's `pdftotext`: the text of a range of pages.
pub const PDFTOTEXT: &str = "/usr/bin/pdftotext";
/// Poppler's `pdftoppm`: one page as a picture.
pub const PDFTOPPM: &str = "/usr/bin/pdftoppm";
/// The three, in the order the image check and `post_build.sh` name them.
pub const PROGRAMS: [&str; 3] = [PDFINFO, PDFTOTEXT, PDFTOPPM];
/// Poppler's licence text, installed beside its files (`buildroot/external.mk`).
pub const POPPLER_LICENSE: &str = "/usr/share/licenses/poppler/COPYING";
/// openjpeg's licence text, installed beside its library.
pub const OPENJPEG_LICENSE: &str = "/usr/share/licenses/openjpeg/LICENSE";

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::{Path, PathBuf};

    /// The names of the three programs, as the scripts write them.
    fn program_names() -> String {
        PROGRAMS
            .iter()
            .map(|p| Path::new(p).file_name().unwrap().to_str().unwrap())
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// The image check and `post_build.sh` name the programs the brain
    /// runs, all three under `/usr/bin`, and the licence texts where
    /// `buildroot/external.mk` installs them.
    #[test]
    fn the_scripts_name_the_programs_and_the_licence_texts_the_brain_uses() {
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let common = std::fs::read_to_string(repo.join("scripts/lib/image-common.sh")).unwrap();
        let post_build = std::fs::read_to_string(repo.join("buildroot/board/embraos/post_build.sh")).unwrap();
        let external = std::fs::read_to_string(repo.join("buildroot/external.mk")).unwrap();
        for p in PROGRAMS {
            assert!(p.starts_with("/usr/bin/"), "{p}");
        }
        let names = program_names();
        assert!(common.contains(&format!("for name in {names}; do")), "assert_document_readers checks {names}");
        assert!(post_build.contains(&format!("for prog in {names}; do")), "post_build.sh checks {names}");
        for text in [POPPLER_LICENSE, OPENJPEG_LICENSE] {
            assert!(external.contains(&format!("$(TARGET_DIR){text}")), "external.mk installs {text}");
            let short = text.strip_prefix("/usr/share/licenses/").unwrap();
            assert!(post_build.contains(short), "post_build.sh checks {short}");
            assert!(common.contains(text), "assert_document_readers reads {text}");
        }
        for defconfig in ["embraos_x86_64_defconfig", "embraos_aarch64_defconfig"] {
            let text = std::fs::read_to_string(repo.join("buildroot/configs").join(defconfig)).unwrap();
            for symbol in ["BR2_PACKAGE_POPPLER=y", "BR2_PACKAGE_POPPLER_UTILS=y", "BR2_PACKAGE_OPENJPEG=y"] {
                assert!(text.lines().any(|l| l == symbol), "{defconfig}: {symbol}");
            }
        }
    }

    /// The image check (`assert_document_readers`) on stand-in root
    /// filesystems: the tree of a good build passes, and each thing the
    /// check is there for is refused by name, with the build's image
    /// removed. The stand-in readelf prints a file's own lines, which are
    /// written in readelf's form.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_image_check_holds_a_root_filesystem_to_the_document_readers() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        use std::process::Command;
        const SHELL: &str = r#"set -euo pipefail; BUILDROOT_DIR="$1"; source "$2"; shift 2; assert_document_readers "$1""#;
        let library = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/lib/image-common.sh");
        let root = std::env::temp_dir().join(format!("embra-document-readers-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let buildroot = root.join("buildroot");
        let write = |path: &Path, text: &str| {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        let executable = |path: &Path| {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        write(&buildroot.join("package/poppler/poppler.mk"), "POPPLER_VERSION = 25.10.0\nPOPPLER_LICENSE = GPL-2.0+\n");
        write(&buildroot.join("package/openjpeg/openjpeg.mk"), "OPENJPEG_VERSION = 2.5.4\n");
        write(&buildroot.join("output/build/poppler-25.10.0/COPYING"), "GNU GENERAL PUBLIC LICENSE\nVersion 2\n");
        write(&buildroot.join("output/build/openjpeg-2.5.4/LICENSE"), "BSD-2-Clause\n");
        let readelf = buildroot.join("output/host/bin/x86_64-buildroot-linux-gnu-readelf");
        write(&readelf, "#!/bin/sh\n[ \"$1\" = -d ] || exit 2\ncat \"$2\"\n");
        executable(&readelf);
        let needed = |names: &[&str]| -> String {
            let mut lines = String::from("Dynamic section at offset 0x1000 contains 3 entries:\n");
            for n in names {
                lines += &format!(" 0x0000000000000001 (NEEDED)             Shared library: [{n}]\n");
            }
            lines
        };

        // The tree of a good build.
        let good = |name: &str| -> PathBuf {
            let tgt = root.join(name);
            for program in ["pdfinfo", "pdftotext", "pdftoppm"] {
                let path = tgt.join("usr/bin").join(program);
                write(&path, &needed(&["libpoppler.so.152", "libstdc++.so.6", "libc.so.6"]));
                executable(&path);
            }
            write(&tgt.join("usr/lib/libpoppler.so.152.0.0"), &needed(&["libopenjp2.so.7", "libfreetype.so.6", "libstdc++.so.6", "libc.so.6"]));
            symlink("libpoppler.so.152.0.0", tgt.join("usr/lib/libpoppler.so.152")).unwrap();
            write(&tgt.join("usr/lib/libopenjp2.so.2.5.4"), &needed(&["libc.so.6"]));
            symlink("libopenjp2.so.2.5.4", tgt.join("usr/lib/libopenjp2.so.7")).unwrap();
            write(&tgt.join("usr/lib/libstdc++.so.6"), "");
            write(&tgt.join("usr/lib/libfreetype.so.6"), "");
            write(&tgt.join("lib/libc.so.6"), "");
            // Another program of the image that starts with neither prefix.
            write(&tgt.join("usr/bin/llama-server"), "");
            write(&tgt.join(POPPLER_LICENSE.trim_start_matches('/')), "GNU GENERAL PUBLIC LICENSE\nVersion 2\n");
            write(&tgt.join(OPENJPEG_LICENSE.trim_start_matches('/')), "BSD-2-Clause\n");
            tgt
        };
        let image = buildroot.join("output/images/embraos.img");
        let check = |tgt: &Path| -> (bool, String, String, bool) {
            write(&image, "image");
            let out = Command::new("bash")
                .args(["-c", SHELL, "check"])
                .arg(&buildroot)
                .arg(&library)
                .arg(tgt)
                .output()
                .expect("bash runs the check");
            (
                out.status.success(),
                String::from_utf8_lossy(&out.stdout).into_owned(),
                String::from_utf8_lossy(&out.stderr).into_owned(),
                image.exists(),
            )
        };

        let tgt = good("good");
        let (ok, said, err, kept) = check(&tgt);
        assert!(ok, "{err}");
        assert!(kept, "a good tree keeps its image");
        assert_eq!(
            said.trim(),
            "document readers: pdfinfo, pdftotext and pdftoppm of Poppler 25.10.0 and no other of its programs, openjpeg 2.5.4 loaded by Poppler's library, every library they load in the rootfs, no TLS, transfer or GLib library, no run path, the two licence texts"
        );

        // Each refusal, on a tree of its own: what is changed, and what the check says.
        type Change = Box<dyn Fn(&Path)>;
        let cases: Vec<(&str, Change, &str)> = vec![
            ("no-pdftoppm", Box::new(|t: &Path| std::fs::remove_file(t.join("usr/bin/pdftoppm")).unwrap()),
             "/usr/bin/pdftoppm is missing from the rootfs"),
            ("pdftohtml", Box::new(move |t: &Path| write(&t.join("usr/bin/pdftohtml"), "")),
             "/usr/bin/pdftohtml is in the rootfs"),
            ("opj", Box::new(move |t: &Path| write(&t.join("usr/bin/opj_decompress"), "")),
             "/usr/bin/opj_decompress is in the rootfs"),
            ("glib-binding", Box::new(move |t: &Path| write(&t.join("usr/lib/libpoppler-glib.so.8"), "")),
             "/usr/lib/libpoppler-glib.so.8 is in the rootfs"),
            ("curl", Box::new(move |t: &Path| {
                write(&t.join("usr/lib/libpoppler.so.152.0.0"), &needed(&["libopenjp2.so.7", "libcurl.so.4", "libc.so.6"]));
                write(&t.join("usr/lib/libcurl.so.4"), "");
            }), "usr/lib/libpoppler.so.152.0.0 in the rootfs loads libcurl.so.4"),
            ("glib", Box::new(move |t: &Path| {
                write(&t.join("usr/lib/libpoppler.so.152.0.0"), &needed(&["libopenjp2.so.7", "libglib-2.0.so.0", "libc.so.6"]));
                write(&t.join("usr/lib/libglib-2.0.so.0"), "");
            }), "loads libglib-2.0.so.0: Poppler is built without GLib"),
            ("no-openjpeg-link", Box::new(move |t: &Path| {
                write(&t.join("usr/lib/libpoppler.so.152.0.0"), &needed(&["libstdc++.so.6", "libc.so.6"]));
            }), "does not load openjpeg's"),
            ("no-openjpeg", Box::new(|t: &Path| {
                std::fs::remove_file(t.join("usr/lib/libopenjp2.so.7")).unwrap();
                std::fs::remove_file(t.join("usr/lib/libopenjp2.so.2.5.4")).unwrap();
            }), "the rootfs holds 1 of the document readers' two libraries"),
            ("absent-library", Box::new(|t: &Path| std::fs::remove_file(t.join("usr/lib/libstdc++.so.6")).unwrap()),
             "loads libstdc++.so.6, which is not in the rootfs"),
            ("run-path", Box::new(move |t: &Path| {
                let mut text = needed(&["libpoppler.so.152", "libc.so.6"]);
                text += " 0x000000000000001d (RUNPATH)            Library runpath: [/home/someone/lib]\n";
                write(&t.join("usr/bin/pdfinfo"), &text);
            }), "usr/bin/pdfinfo in the rootfs carries a run path: /home/someone/lib"),
            // The same with more of the section after the run path than a
            // pipe holds (64 KiB): a pipe into `grep -q` let it through, the
            // writer dying of the closed pipe once grep had its line.
            ("run-path-in-a-long-section", Box::new(move |t: &Path| {
                let mut text = String::from("Dynamic section at offset 0x1000 contains 3004 entries:\n");
                text += " 0x000000000000001d (RUNPATH)            Library runpath: [/home/someone/lib]\n";
                text += &needed(&["libpoppler.so.152", "libc.so.6"]);
                for n in 0..3000 {
                    text += &format!(" 0x000000007fff{n:04x} (<unknown>: 7fff{n:04x})   0x0\n");
                }
                assert!(text.len() > 100_000);
                write(&t.join("usr/bin/pdfinfo"), &text);
            }), "usr/bin/pdfinfo in the rootfs carries a run path: /home/someone/lib"),
            ("licence", Box::new(move |t: &Path| write(&t.join(POPPLER_LICENSE.trim_start_matches('/')), "another text\n")),
             "/usr/share/licenses/poppler/COPYING in the rootfs is missing or is not COPYING of Poppler 25.10.0"),
            ("no-licence", Box::new(|t: &Path| std::fs::remove_file(t.join(OPENJPEG_LICENSE.trim_start_matches('/'))).unwrap()),
             "/usr/share/licenses/openjpeg/LICENSE in the rootfs is missing or is not LICENSE of openjpeg 2.5.4"),
        ];
        for (name, change, words) in cases {
            let tgt = good(name);
            change(&tgt);
            let (ok, _, err, kept) = check(&tgt);
            assert!(!ok, "{name}: the tree is refused");
            assert!(err.contains(words), "{name}: {err}");
            assert!(!kept, "{name}: the image of the build is removed");
        }

        // A tree that Buildroot's readelf cannot reach is refused before anything is read.
        std::fs::remove_file(&readelf).unwrap();
        let (ok, _, err, _) = check(&good("no-readelf"));
        assert!(!ok && err.contains("Buildroot's readelf is not under"), "{err}");
        std::fs::remove_dir_all(&root).unwrap();
    }
}
