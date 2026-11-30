//! The fonts of the web console, held to their list (`embra_tools_core::font`)
//! and to their source (`scripts/fonts.sources`): every face of every
//! bundled typeface is a file under `embra-web-ui/assets/fonts/`, a TrueType
//! file (the display console's WPE is built without WOFF2), byte for byte
//! the file of the source's commit, and each family's licence is beside it.

use embra_tools_core::font::TYPEFACES;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

fn fonts_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../embra-web-ui/assets/fonts")
}

/// The list's lines: the sha256 and the place of each file.
fn sources() -> Vec<(String, String)> {
    let list = std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/fonts.sources")).expect("scripts/fonts.sources");
    list.lines()
        .filter(|l| !l.is_empty() && !l.starts_with('#') && !l.starts_with("commit "))
        .map(|l| {
            let mut words = l.split_whitespace();
            (words.next().unwrap().to_string(), words.next().unwrap().to_string())
        })
        .collect()
}

#[test]
fn every_bundled_face_is_its_sources_truetype_file_with_its_licence_beside_it() {
    let dir = fonts_dir();
    let listed = sources();
    let mut expected: Vec<String> = Vec::new();
    for t in TYPEFACES {
        for face in t.faces {
            let path = dir.join(t.dir).join(face.file);
            let bytes = std::fs::read(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
            assert!(
                bytes.starts_with(&[0, 1, 0, 0]) || bytes.starts_with(b"true"),
                "{}/{} is a TrueType file (the display console reads no WOFF2)",
                t.dir,
                face.file
            );
            expected.push(format!("{}/{}", t.dir, face.file));
        }
        let licence = std::fs::read_to_string(dir.join(t.dir).join("OFL.txt")).unwrap_or_else(|e| panic!("{}/OFL.txt: {e}", t.dir));
        assert!(licence.contains("SIL OPEN FONT LICENSE Version 1.1"), "{}: the licence is the OFL 1.1", t.dir);
        expected.push(format!("{}/OFL.txt", t.dir));
    }
    expected.sort();
    let mut places: Vec<String> = listed.iter().map(|(_, p)| p.clone()).collect();
    places.sort();
    assert_eq!(places, expected, "the source list names every bundled file and no other");
    let on_disk: Vec<String> = {
        let mut v = Vec::new();
        for family in std::fs::read_dir(&dir).unwrap() {
            let family = family.unwrap();
            for file in std::fs::read_dir(family.path()).unwrap() {
                v.push(format!("{}/{}", family.file_name().to_string_lossy(), file.unwrap().file_name().to_string_lossy()));
            }
        }
        v.sort();
        v
    };
    assert_eq!(on_disk, expected, "assets/fonts holds the bundled files and nothing else");
    for (digest, place) in &listed {
        let got = format!("{:x}", Sha256::digest(std::fs::read(dir.join(place)).unwrap()));
        assert_eq!(&got, digest, "{place} is the file of the source's commit");
    }
}
