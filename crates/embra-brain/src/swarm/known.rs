//! The machines this instance was paired with, on STATE.
//!
//! Two operators compare a pairing code once. After that each machine
//! keeps the other as known: its name, and its CA certificate, whose key
//! is the machine. An invitation between two machines that know each other
//! needs no code. The brain writes the list and hands it to the swarm
//! service with its greeting; it is on STATE, so it travels with a backup.
//! A CA certificate is no secret.
//!
//! One machine a line: the SHA-256 of its CA's public key in hex, its name,
//! its CA certificate (DER) in base64. A record of another shape is an
//! error and is never half read.

use std::path::Path;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use embra_common::proto::swarm as wire;
use embra_swarm::charter::instance_name_ok;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Known {
    /// The machine: the SHA-256 of its CA's public key, in hex.
    pub id: String,
    pub name: String,
    pub ca_certificate: Vec<u8>,
}

const HEAD: &str = "# The machines this instance was paired with (embraOS-Epoch-Swarm, experimental): an invitation between two machines that know each other needs no pairing code.\n";

fn id_ok(id: &str) -> bool {
    id.len() == 64 && id.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub(crate) fn parse(text: &str) -> Result<Vec<Known>, String> {
    let mut list: Vec<Known> = Vec::new();
    for (number, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let fields: Vec<&str> = line.split_whitespace().collect();
        let [id, name, certificate] = fields[..] else {
            return Err(format!("line {}: a machine is its id, its name and its certificate", number + 1));
        };
        if !id_ok(id) || !instance_name_ok(name) {
            return Err(format!("line {}: not a machine's id and name", number + 1));
        }
        let ca_certificate = STANDARD.decode(certificate).map_err(|_| format!("line {}: the certificate is not base64", number + 1))?;
        if list.iter().any(|known| known.id == id) {
            return Err(format!("line {}: the machine is there twice", number + 1));
        }
        list.push(Known { id: id.to_string(), name: name.to_string(), ca_certificate });
    }
    Ok(list)
}

pub(crate) fn text(list: &[Known]) -> String {
    let mut text = HEAD.to_string();
    for known in list {
        text.push_str(&format!("{} {} {}\n", known.id, known.name, STANDARD.encode(&known.ca_certificate)));
    }
    text
}

/// The list on this machine: no file is no machine.
pub(crate) fn read(path: &Path) -> Result<Vec<Known>, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => parse(&text).map_err(|why| format!("{}: {why}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(format!("{} could not be read: {e}", path.display())),
    }
}

/// Writes the list whole: a temporary file beside it, synced and renamed
/// over, so a reader finds the old list or the new one.
fn write(path: &Path, list: &[Known]) -> std::io::Result<()> {
    use std::io::Write;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = std::path::PathBuf::from(tmp);
    let mut file = std::fs::File::create(&tmp)?;
    file.write_all(text(list).as_bytes())?;
    file.sync_all()?;
    drop(file);
    std::fs::rename(&tmp, path)
}

/// Keeps a machine that was just paired. A machine that is known already
/// takes the name and the certificate it showed now: a CA certificate is
/// issued again with its key when the machine is named. `Ok(true)`: the
/// list changed. A machine whose id or name is none is not kept.
pub(crate) fn keep(path: &Path, machine: &wire::PairedMachine) -> Result<bool, String> {
    let known = Known { id: hex::encode(&machine.id), name: machine.name.clone(), ca_certificate: machine.ca_certificate.clone() };
    if !id_ok(&known.id) || !instance_name_ok(&known.name) || known.ca_certificate.is_empty() {
        return Err("the machine that was paired has no id, name and certificate to keep".to_string());
    }
    let mut list = read(path)?;
    match list.iter_mut().find(|held| held.id == known.id) {
        Some(held) if *held == known => return Ok(false),
        Some(held) => *held = known,
        None => list.push(known),
    }
    write(path, &list).map_err(|e| format!("{} could not be written: {e}", path.display()))?;
    Ok(true)
}

/// The list as the service is handed it.
pub(crate) fn for_the_service(list: &[Known]) -> Vec<wire::KnownMachine> {
    list.iter().map(|known| wire::KnownMachine { name: known.name.clone(), ca_certificate: known.ca_certificate.clone() }).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("embra-brain-known-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    fn paired(id: u8, name: &str, certificate: &[u8]) -> wire::PairedMachine {
        wire::PairedMachine { id: vec![id; 32], name: name.into(), ca_certificate: certificate.to_vec() }
    }

    /// A machine that was paired is kept on STATE and read back; one that
    /// is known already takes the name and the certificate it showed now;
    /// the same again changes nothing. No file is no machine.
    #[test]
    fn a_paired_machine_is_kept_and_read_back() {
        let dir = scratch("keep");
        let path = dir.join("state/swarm/known");
        assert_eq!(read(&path), Ok(Vec::new()), "no file is no machine");
        assert_eq!(keep(&path, &paired(7, "boreas", &[1, 2, 3])), Ok(true));
        assert_eq!(keep(&path, &paired(9, "cirrus", &[4, 5])), Ok(true));
        assert_eq!(keep(&path, &paired(7, "boreas", &[1, 2, 3])), Ok(false), "known as it is");
        let list = read(&path).unwrap();
        assert_eq!(list.iter().map(|k| (k.id.as_str(), k.name.as_str(), k.ca_certificate.as_slice())).collect::<Vec<_>>(), [(&"07".repeat(32)[..], "boreas", &[1u8, 2, 3][..]), (&"09".repeat(32)[..], "cirrus", &[4u8, 5][..])]);
        // The machine was named again: its certificate was issued again with its key.
        assert_eq!(keep(&path, &paired(7, "north", &[8, 8, 8])), Ok(true));
        let list = read(&path).unwrap();
        assert_eq!((list.len(), list[0].name.as_str(), list[0].ca_certificate.as_slice()), (2, "north", &[8u8, 8, 8][..]));
        assert_eq!(for_the_service(&list), [wire::KnownMachine { name: "north".into(), ca_certificate: vec![8, 8, 8] }, wire::KnownMachine { name: "cirrus".into(), ca_certificate: vec![4, 5] }]);
        let written = std::fs::read_to_string(&path).unwrap();
        assert!(written.starts_with("# The machines this instance was paired with") && written.lines().count() == 3, "{written}");
        assert_eq!(parse(&written), Ok(list));

        for bad in [paired(7, "two words", &[1]), paired(7, "boreas", &[]), wire::PairedMachine { id: vec![7; 31], name: "boreas".into(), ca_certificate: vec![1] }] {
            assert_eq!(keep(&path, &bad), Err("the machine that was paired has no id, name and certificate to keep".to_string()));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A list of another shape is an error that names its line, never a
    /// list read in part.
    #[test]
    fn a_list_of_another_shape_is_not_half_read() {
        let id = "ab".repeat(32);
        let good = format!("{id} boreas AQID\n");
        assert_eq!(parse(&good).map(|list| list.len()), Ok(1));
        assert_eq!(parse(&format!("# a comment\n\n{good}")).map(|list| list.len()), Ok(1));
        for (text, why) in [
            (format!("{good}{id} boreas\n"), "line 2: a machine is its id, its name and its certificate"),
            (format!("{good}{id} boreas AQID extra\n"), "line 2: a machine is its id, its name and its certificate"),
            (format!("{} boreas AQID\n", "AB".repeat(32)), "line 1: not a machine's id and name"),
            (format!("{} boreas AQID\n", "ab".repeat(31)), "line 1: not a machine's id and name"),
            (format!("{id} -boreas AQID\n"), "line 1: not a machine's id and name"),
            (format!("{id} boreas not*base64\n"), "line 1: the certificate is not base64"),
            (format!("{good}{good}"), "line 2: the machine is there twice"),
        ] {
            assert_eq!(parse(&text), Err(why.to_string()), "{text}");
        }
        let dir = scratch("shape");
        let path = dir.join("known");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(&path, "nonsense\n").unwrap();
        assert_eq!(read(&path), Err(format!("{}: line 1: a machine is its id, its name and its certificate", path.display())));
        assert!(keep(&path, &paired(7, "boreas", &[1])).is_err(), "a list that does not read is not written over");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "nonsense\n");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
