//! Disk encryption's contract: STATE and DATA as LUKS2 volumes (the plan of
//! 2026-12-05, stage C).
//!
//! What a volume is, told from its first bytes ([`classify`]) and from
//! cryptsetup's own dump ([`dump_says_reencrypting`]); the names of the two
//! mappings; the mapping that is open over a partition, read from sysfs; and
//! the one builder of a cryptsetup call ([`command`]), which embra-init (in
//! a child that changes its root into the slot's SquashFS) and embra-update
//! (in the running root) both use. The passphrase never rides an argument:
//! it goes on the child's standard input, `--key-file -`.

use std::path::Path;
use std::process::Command;

/// The programs, in the slot's root filesystem.
pub const CRYPTSETUP: &str = "/usr/sbin/cryptsetup";
pub const E2FSCK: &str = "/sbin/e2fsck";
pub const RESIZE2FS: &str = "/sbin/resize2fs";
pub const E2LABEL: &str = "/sbin/e2label";
/// Lists a volume's block groups and their free blocks: the encryption
/// counts a volume's room with it where resize2fs's estimate refuses.
pub const DUMPE2FS: &str = "/sbin/dumpe2fs";
/// The ext4 label a volume carries while it is encrypted where it is, set
/// by the updater after the shrink and before cryptsetup starts, and put
/// back (STATE, DATA) inside the mapping at the end. A cut while the new
/// header is placed can leave ext4's first blocks in place over a volume
/// whose first 16 MiB were partly overwritten (C0 of the plan of
/// 2026-12-05): the label is what tells embra-init not to mount it. 16
/// bytes, the whole of `s_volume_name`.
pub const ENCRYPTING_LABEL: &str = "embra-encrypting";
/// The mapping STATE is opened as (`/dev/mapper/embra-state`).
pub const STATE_MAPPING: &str = "embra-state";
/// The mapping DATA is opened as.
pub const DATA_MAPPING: &str = "embra-data";
/// What the initramfs leaves for embrad when a boot has to encrypt (an
/// unfinished encryption, one volume encrypted beside a plain one, or
/// `embra.mode=encrypt`): embrad runs the encryption whatever the kernel line
/// says.
pub const RESUME_MARK: &str = "/run/embra/encrypt-resume";
/// The longest disk passphrase: cryptsetup's own limit for one, and the
/// longest the boot prompt reads (`console::SECRET_MAX_BYTES`).
pub const PASSPHRASE_MAX_BYTES: usize = crate::console::SECRET_MAX_BYTES;
/// The shortest new disk passphrase, in characters.
pub const PASSPHRASE_MIN_CHARS: usize = 8;
/// How many first bytes [`classify`] reads: a LUKS header's magic and an
/// ext4 superblock's both lie in them.
pub const FIRST_BYTES: usize = 4096;

/// What a partition holds, by its first bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VolumeKind {
    Luks2,
    /// A LUKS1 header: no volume of embraOS is one; refused.
    Luks1,
    /// A plain ext4 filesystem. `errors` when its superblock says it has
    /// errors (`EXT2_ERROR_FS` in `s_state`: resize2fs sets it while it
    /// works), which a check fixes first; `encrypting` when its label is
    /// [`ENCRYPTING_LABEL`]: an encryption was under way, and the volume is
    /// not mounted.
    Ext4 { errors: bool, encrypting: bool },
    Other,
}

/// What a partition holds, by its first [`FIRST_BYTES`]: the LUKS magic
/// and version at the start, or ext4's magic at byte 1080 with its state at
/// 1082 and its label at 1144 (the superblock at 1024: `s_magic` +56,
/// `s_state` +58, `s_volume_name` +120).
pub fn classify(first: &[u8]) -> VolumeKind {
    const LUKS_MAGIC: &[u8] = b"LUKS\xba\xbe";
    if first.len() >= 8 && &first[..6] == LUKS_MAGIC {
        return match u16::from_be_bytes([first[6], first[7]]) {
            2 => VolumeKind::Luks2,
            1 => VolumeKind::Luks1,
            _ => VolumeKind::Other,
        };
    }
    if first.len() >= 1160 && u16::from_le_bytes([first[1080], first[1081]]) == 0xEF53 {
        let state = u16::from_le_bytes([first[1082], first[1083]]);
        let label = &first[1144..1160];
        let label = &label[..label.iter().position(|b| *b == 0).unwrap_or(label.len())];
        return VolumeKind::Ext4 { errors: state & 0x0002 != 0, encrypting: label == ENCRYPTING_LABEL.as_bytes() };
    }
    VolumeKind::Other
}

/// Why a new disk passphrase is refused, or `None`. It is typed at the
/// boot prompt, which reads the keyboard in the kernel's own layout (US)
/// on the display and bytes on the serial line, so only printable ASCII is
/// the same at both: letters, digits, punctuation and the space. At least
/// [`PASSPHRASE_MIN_CHARS`] of them, at most [`PASSPHRASE_MAX_BYTES`].
/// Unlocking checks no rule: the volume says whether a passphrase opens it.
pub fn new_passphrase_refusal(passphrase: &[u8]) -> Option<String> {
    if passphrase.len() < PASSPHRASE_MIN_CHARS {
        return Some(format!("A disk passphrase has at least {PASSPHRASE_MIN_CHARS} characters."));
    }
    if passphrase.len() > PASSPHRASE_MAX_BYTES {
        return Some(format!("A disk passphrase has at most {PASSPHRASE_MAX_BYTES} characters."));
    }
    if passphrase.iter().any(|b| !(b' '..=b'~').contains(b)) {
        return Some("A disk passphrase is letters, digits, punctuation and spaces (printable ASCII): the boot prompt reads the keyboard in the US layout, and only those characters are the same on the display and on the serial line.".to_string());
    }
    None
}

/// The size of the ext4 filesystem whose first bytes these are, in bytes:
/// its block count (`s_blocks_count_lo` at +4, `s_blocks_count_hi` at
/// +0x150 when the 64bit feature, `s_feature_incompat` 0x80 at +0x60, is
/// on) times its block size (1024 << `s_log_block_size` at +24), the
/// superblock at 1024. `None` without ext4's magic.
pub fn ext4_bytes(first: &[u8]) -> Option<u64> {
    const SB: usize = 1024;
    let u32_at = |off: usize| -> Option<u32> { first.get(SB + off..SB + off + 4).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]])) };
    if first.get(SB + 56..SB + 58)? != 0xEF53u16.to_le_bytes() {
        return None;
    }
    let lo = u32_at(4)? as u64;
    let hi = if u32_at(0x60)? & 0x80 != 0 { u32_at(0x150)? as u64 } else { 0 };
    let log = u32_at(24)?;
    if log > 6 {
        return None;
    }
    Some(((hi << 32) | lo) * (1024u64 << log))
}

/// The first bytes of a partition, for [`classify`].
pub fn first_bytes(device: &Path) -> std::io::Result<Vec<u8>> {
    use std::io::Read;
    let mut buf = vec![0u8; FIRST_BYTES];
    let mut f = std::fs::File::open(device)?;
    let mut n = 0;
    while n < buf.len() {
        match f.read(&mut buf[n..])? {
            0 => break,
            k => n += k,
        }
    }
    buf.truncate(n);
    Ok(buf)
}

/// Whether `cryptsetup luksDump --dump-json-metadata` says an encryption
/// (or any reencryption) is unfinished: a mandatory requirement whose name
/// begins with `online-reencrypt` (`online-reencrypt-v2` and later), as
/// cryptsetup sets it before its first write and clears it at the end.
pub fn dump_says_reencrypting(json: &str) -> bool {
    let Some(at) = json.find("\"requirements\"") else { return false };
    let rest = &json[at..];
    let Some(m) = rest.find("\"mandatory\"") else { return false };
    let rest = &rest[m..];
    let (Some(open), Some(close)) = (rest.find('['), rest.find(']')) else { return false };
    open < close && rest[open..close].contains("\"online-reencrypt")
}

/// The crypt mapping open over a partition (`vda4`), by sysfs: a holder of
/// the partition whose device-mapper uuid begins with `CRYPT-LUKS2-`, and
/// its name. `sysfs` is `/sys` on a machine.
pub fn mapping_over_in(sysfs: &Path, partition: &str) -> Option<String> {
    let holders = sysfs.join("class/block").join(partition).join("holders");
    let mut found: Vec<String> = std::fs::read_dir(holders)
        .ok()?
        .flatten()
        .filter_map(|holder| {
            let dm = sysfs.join("class/block").join(holder.file_name()).join("dm");
            let uuid = std::fs::read_to_string(dm.join("uuid")).ok()?;
            uuid.trim().starts_with("CRYPT-LUKS2-").then(|| std::fs::read_to_string(dm.join("name")).ok()).flatten()
        })
        .map(|name| name.trim().to_string())
        .collect();
    found.sort();
    found.into_iter().next()
}

/// The block device a mount point is mounted from, by the kernel's table
/// (`/proc/mounts`): its source field, as the kernel wrote it.
pub fn source_of_mount(mounts: &str, mount_point: &str) -> Option<String> {
    mounts.lines().find_map(|line| {
        let mut fields = line.split_whitespace();
        let (source, point) = (fields.next()?, fields.next()?);
        (point == mount_point).then(|| source.to_string())
    })
}

/// Whether a mount's source is a LUKS2 crypt mapping: `/dev/mapper/<name>`
/// or `/dev/dm-N`, whose device-mapper uuid in sysfs begins with
/// `CRYPT-LUKS2-`.
pub fn is_crypt_mapping_in(sysfs: &Path, source: &str) -> bool {
    let dm = if let Some(name) = source.strip_prefix("/dev/mapper/") {
        // The mapping's dm-N, by the name sysfs gives each.
        let Ok(entries) = std::fs::read_dir(sysfs.join("class/block")) else { return false };
        entries.flatten().map(|e| e.path()).find(|p| {
            std::fs::read_to_string(p.join("dm/name")).is_ok_and(|n| n.trim() == name)
        })
    } else {
        source.strip_prefix("/dev/").map(|dev| sysfs.join("class/block").join(dev))
    };
    dm.and_then(|d| std::fs::read_to_string(d.join("dm/uuid")).ok()).is_some_and(|u| u.trim().starts_with("CRYPT-LUKS2-"))
}

/// Whether STATE and DATA run encrypted, as the status surfaces say it:
/// each one's mount by the kernel's table (`mounts`, /proc/mounts) and
/// sysfs. `Some(true)` for a LUKS2 crypt mapping, `Some(false)` for
/// anything else, `None` when the mount point is not mounted.
pub fn mount_is_encrypted(mounts: &str, sysfs: &Path, mount_point: &str) -> Option<bool> {
    let source = mounts.lines().rev().find_map(|line| {
        let mut fields = line.split_whitespace();
        let (source, point) = (fields.next()?, fields.next()?);
        (point == mount_point).then(|| source.to_string())
    })?;
    Some(is_crypt_mapping_in(sysfs, &source))
}

/// The word the status surfaces say for STATE and DATA together:
/// `encrypted`, `not encrypted`, `partly encrypted`, or `unknown` while
/// either is not mounted (an encryption boot runs them on tmpfs).
pub fn encryption_word(state: Option<bool>, data: Option<bool>) -> &'static str {
    match (state, data) {
        (Some(true), Some(true)) => "encrypted",
        (Some(false), Some(false)) => "not encrypted",
        (Some(_), Some(_)) => "partly encrypted",
        _ => "unknown",
    }
}

/// How a cryptsetup call ended, by its exit code (cryptsetup(8)).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Ok,
    /// 2: no key slot opens with the passphrase given.
    WrongPassphrase,
    /// 3: not enough memory, which the key derivation asks for.
    OutOfMemory,
    /// 5: the device is busy or the mapping exists.
    Busy,
    /// Any other code, or none (a signal).
    Failed(Option<i32>),
}

pub fn outcome(code: Option<i32>) -> Outcome {
    match code {
        Some(0) => Outcome::Ok,
        Some(2) => Outcome::WrongPassphrase,
        Some(3) => Outcome::OutOfMemory,
        Some(5) => Outcome::Busy,
        other => Outcome::Failed(other),
    }
}

/// The one builder of a cryptsetup call. `root` is the root filesystem the
/// program and its libraries come from: `/` in the running OS, the slot's
/// mounted SquashFS in the initramfs, where the child changes its root
/// there before it runs (so the program is the signed image's, and the
/// initramfs stays one static program). The environment is
/// `DM_DISABLE_UDEV=1` alone (libdevmapper makes its own nodes; udev runs
/// for input alone), `--batch-mode` comes first (cryptsetup asks nothing:
/// a header restore would otherwise wait for a typed YES), and `dir` is
/// the working directory, which must be writable: an encryption in place
/// writes its temporary header there. No argument may carry a secret: a
/// passphrase goes on the child's standard input with `--key-file -`.
pub fn command(root: &Path, dir: &Path, args: &[&str]) -> Command {
    let mut cmd = tool(CRYPTSETUP, root, dir);
    cmd.env("DM_DISABLE_UDEV", "1").arg("--batch-mode").args(args);
    cmd
}

/// A program of the slot's root (e2fsck, resize2fs, e2label) the way
/// [`command`] runs cryptsetup: from `root`, in `dir`, with no environment.
pub fn tool(program: &str, root: &Path, dir: &Path) -> Command {
    let mut cmd = Command::new(program);
    cmd.env_clear();
    if root == Path::new("/") {
        cmd.current_dir(dir);
    } else {
        // The C strings are made here, before the fork; a path with a NUL in
        // it makes the child fail before exec, never run in another root.
        let paths = path_c(root).zip(path_c(dir));
        // SAFETY: the closure runs in the forked child before exec and calls
        // only async-signal-safe functions (chroot, chdir) on C strings made
        // before the fork; it allocates nothing.
        unsafe {
            use std::os::unix::process::CommandExt;
            cmd.pre_exec(move || {
                let Some((root, dir)) = &paths else {
                    return Err(std::io::Error::from_raw_os_error(libc::EINVAL));
                };
                if libc::chroot(root.as_ptr()) != 0 || libc::chdir(dir.as_ptr()) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    cmd
}

fn path_c(path: &Path) -> Option<std::ffi::CString> {
    use std::os::unix::ffi::OsStrExt;
    std::ffi::CString::new(path.as_os_str().as_bytes()).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ext4(state: u16) -> Vec<u8> {
        let mut b = vec![0u8; FIRST_BYTES];
        b[1080..1082].copy_from_slice(&0xEF53u16.to_le_bytes());
        b[1082..1084].copy_from_slice(&state.to_le_bytes());
        b
    }

    #[test]
    fn a_luks2_header_is_told_from_ext4_luks1_and_anything_else_by_its_first_bytes() {
        let mut luks = vec![0u8; FIRST_BYTES];
        luks[..6].copy_from_slice(b"LUKS\xba\xbe");
        luks[6..8].copy_from_slice(&2u16.to_be_bytes());
        assert_eq!(classify(&luks), VolumeKind::Luks2);
        luks[6..8].copy_from_slice(&1u16.to_be_bytes());
        assert_eq!(classify(&luks), VolumeKind::Luks1);
        luks[6..8].copy_from_slice(&7u16.to_be_bytes());
        assert_eq!(classify(&luks), VolumeKind::Other);
        assert_eq!(classify(&ext4(0x0001)), VolumeKind::Ext4 { errors: false, encrypting: false });
        assert_eq!(classify(&vec![0u8; FIRST_BYTES]), VolumeKind::Other, "zeroes");
        assert_eq!(classify(&[]), VolumeKind::Other, "nothing read");
        assert_eq!(classify(&ext4(0x0001)[..1000]), VolumeKind::Other, "too short to hold a superblock");
        // A LUKS2 header wins over leftover ext4 bytes behind it.
        let mut both = ext4(0x0001);
        both[..6].copy_from_slice(b"LUKS\xba\xbe");
        both[6..8].copy_from_slice(&2u16.to_be_bytes());
        assert_eq!(classify(&both), VolumeKind::Luks2);
    }

    #[test]
    fn an_ext4_superblock_that_says_errors_is_read_as_such() {
        assert_eq!(classify(&ext4(0x0002)), VolumeKind::Ext4 { errors: true, encrypting: false });
        assert_eq!(classify(&ext4(0x0003)), VolumeKind::Ext4 { errors: true, encrypting: false });
        assert_eq!(classify(&ext4(0x0000)), VolumeKind::Ext4 { errors: false, encrypting: false }, "not cleanly unmounted is no error: ext4 replays its journal");
    }

    fn labelled(label: &[u8]) -> Vec<u8> {
        let mut b = ext4(0x0001);
        b[1144..1144 + label.len()].copy_from_slice(label);
        b
    }

    #[test]
    fn an_ext4_filesystems_size_is_its_blocks_times_its_block_size() {
        let mut b = ext4(0x0001);
        b[1024 + 4..1024 + 8].copy_from_slice(&57344u32.to_le_bytes());
        b[1024 + 24..1024 + 28].copy_from_slice(&2u32.to_le_bytes());
        assert_eq!(ext4_bytes(&b), Some(57344 * 4096), "224 MiB of 4 KiB blocks");
        // The high half counts only under the 64bit feature.
        b[1024 + 0x150..1024 + 0x154].copy_from_slice(&1u32.to_le_bytes());
        assert_eq!(ext4_bytes(&b), Some(57344 * 4096));
        b[1024 + 0x60..1024 + 0x64].copy_from_slice(&0x80u32.to_le_bytes());
        assert_eq!(ext4_bytes(&b), Some(((1u64 << 32) + 57344) * 4096));
        assert_eq!(ext4_bytes(&vec![0u8; FIRST_BYTES]), None, "no magic");
        assert_eq!(ext4_bytes(&b[..1100]), None, "too short");
    }

    #[test]
    fn an_ext4_volume_labelled_as_encrypting_is_told_from_one_named_state_or_data() {
        assert_eq!(ENCRYPTING_LABEL.len(), 16, "the whole of s_volume_name");
        assert_eq!(classify(&labelled(ENCRYPTING_LABEL.as_bytes())), VolumeKind::Ext4 { errors: false, encrypting: true });
        for other in [&b"STATE"[..], b"DATA", b"embra-encryptin", b"embra-encrypting"[..15].as_ref(), b""] {
            assert_eq!(classify(&labelled(other)), VolumeKind::Ext4 { errors: false, encrypting: false }, "{other:?}");
        }
        let mut both = labelled(ENCRYPTING_LABEL.as_bytes());
        both[1082..1084].copy_from_slice(&0x0002u16.to_le_bytes());
        assert_eq!(classify(&both), VolumeKind::Ext4 { errors: true, encrypting: true });
    }

    /// `cryptsetup luksDump --dump-json-metadata` of a volume after
    /// `reencrypt --encrypt --init-only` (C0 of the plan of 2026-12-05,
    /// cryptsetup 2.8.4): json-c's pretty print over many lines. The salts
    /// and digests are cut short.
    const DUMP_UNFINISHED: &str = r#"{
  "keyslots":{
    "0":{
      "type":"luks2",
      "key_size":64,
      "af":{
        "type":"luks1",
        "stripes":4000,
        "hash":"sha256"
      },
      "area":{
        "type":"raw",
        "offset":"32768",
        "size":"258048",
        "encryption":"aes-xts-plain64",
        "key_size":64
      },
      "kdf":{
        "type":"argon2id",
        "time":6,
        "memory":963898,
        "cpus":2,
        "salt":"w46a1V"
      }
    },
    "1":{
      "area":{
        "offset":"290816",
        "size":"4096",
        "type":"datashift",
        "shift_size":"16777216"
      },
      "type":"reencrypt",
      "key_size":1,
      "mode":"encrypt",
      "direction":"backward",
      "priority":0
    }
  },
  "tokens":{},
  "segments":{
    "0":{
      "type":"linear",
      "offset":"251658240",
      "size":"16777216"
    },
    "4":{
      "type":"crypt",
      "offset":"16777216",
      "size":"dynamic",
      "iv_tweak":"0",
      "encryption":"aes-xts-plain64",
      "sector_size":512,
      "flags":[
        "backup-final"
      ]
    }
  },
  "digests":{
    "0":{
      "type":"pbkdf2",
      "keyslots":[
        "0"
      ],
      "segments":[
        "4"
      ],
      "hash":"sha256",
      "iterations":505094,
      "salt":"ONdPzS",
      "digest":"F8AS5M"
    }
  },
  "config":{
    "json_size":"12288",
    "keyslots_size":"16744448",
    "requirements":{
      "mandatory":[
        "online-reencrypt-v2"
      ]
    }
  }
}"#;

    #[test]
    fn a_header_whose_requirements_name_a_reencryption_is_unfinished() {
        assert!(dump_says_reencrypting(DUMP_UNFINISHED), "cryptsetup's own dump, over many lines");
        let finished = DUMP_UNFINISHED.replace(",\n    \"requirements\":{\n      \"mandatory\":[\n        \"online-reencrypt-v2\"\n      ]\n    }", "");
        assert!(!finished.contains("requirements"), "the fixture's requirement taken out");
        assert!(!dump_says_reencrypting(&finished), "the keyslot named reencrypt is no requirement");
        let unfinished = r#"{"keyslots":{"0":{"type":"luks2"}},"config":{"json_size":"12288","keyslots_size":"16744448","requirements":{"mandatory":["online-reencrypt-v2"]}}}"#;
        assert!(dump_says_reencrypting(unfinished));
        let finished = r#"{"keyslots":{"0":{"type":"luks2"}},"config":{"json_size":"12288","keyslots_size":"16744448"}}"#;
        assert!(!dump_says_reencrypting(finished));
        let other = r#"{"config":{"requirements":{"mandatory":["something-else"]}},"note":"online-reencrypt"}"#;
        assert!(!dump_says_reencrypting(other), "the word outside the requirements does not count");
        assert!(dump_says_reencrypting(r#"{"config":{"requirements":{"mandatory":["online-reencrypt-v3", "x"]}}}"#));
        assert!(!dump_says_reencrypting(""));
    }

    #[test]
    fn a_mapping_is_found_over_its_partition_by_its_holder_and_its_name() {
        let root = std::env::temp_dir().join(format!("embra-boot-luks-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let block = root.join("class/block");
        for (dev, name, uuid) in [("dm-0", "embra-data", "CRYPT-LUKS2-0123abcd-embra-data"), ("dm-1", "other", "LVM-xyz")] {
            std::fs::create_dir_all(block.join(dev).join("dm")).unwrap();
            std::fs::write(block.join(dev).join("dm/name"), format!("{name}\n")).unwrap();
            std::fs::write(block.join(dev).join("dm/uuid"), format!("{uuid}\n")).unwrap();
        }
        std::fs::create_dir_all(block.join("vda5/holders/dm-0")).unwrap();
        std::fs::create_dir_all(block.join("vda4/holders/dm-1")).unwrap();
        std::fs::create_dir_all(block.join("vda3/holders")).unwrap();
        assert_eq!(mapping_over_in(&root, "vda5").as_deref(), Some("embra-data"));
        assert_eq!(mapping_over_in(&root, "vda4"), None, "a holder that is no crypt mapping");
        assert_eq!(mapping_over_in(&root, "vda3"), None, "no holder");
        assert_eq!(mapping_over_in(&root, "vdz9"), None, "no such partition");
        assert!(is_crypt_mapping_in(&root, "/dev/mapper/embra-data"));
        assert!(is_crypt_mapping_in(&root, "/dev/dm-0"));
        assert!(!is_crypt_mapping_in(&root, "/dev/dm-1"));
        assert!(!is_crypt_mapping_in(&root, "/dev/vda5"));
        let mounts = "/dev/mapper/embra-data /embra/data ext4 rw,relatime 0 0\n/dev/vda4 /embra/state ext4 rw 0 0\n";
        assert_eq!(source_of_mount(mounts, "/embra/data").as_deref(), Some("/dev/mapper/embra-data"));
        assert_eq!(source_of_mount(mounts, "/embra/state").as_deref(), Some("/dev/vda4"));
        assert_eq!(source_of_mount(mounts, "/embra"), None);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn every_cryptsetup_command_has_no_environment_but_the_udev_switch_and_no_secret_in_its_arguments() {
        let cmd = command(Path::new("/"), Path::new("/run"), &["open", "--type", "luks2", "--key-file", "-", "/dev/vda4", STATE_MAPPING]);
        assert_eq!(cmd.get_program(), CRYPTSETUP);
        let args: Vec<String> = cmd.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
        assert_eq!(args[0], "--batch-mode", "first");
        assert!(args.windows(2).any(|w| w == ["--key-file", "-"]), "the passphrase on standard input");
        let envs: Vec<(String, Option<String>)> = cmd.get_envs().map(|(k, v)| (k.to_string_lossy().into_owned(), v.map(|v| v.to_string_lossy().into_owned()))).collect();
        assert_eq!(envs, [("DM_DISABLE_UDEV".to_string(), Some("1".to_string()))]);
        assert_eq!(cmd.get_current_dir(), Some(Path::new("/run")), "a writable working directory");
        // In the initramfs the child changes its root first: the program's
        // path is the slot's.
        let cmd = command(Path::new("/mnt/root"), Path::new("/run"), &["isLuks", "/dev/vda4"]);
        assert_eq!(cmd.get_program(), CRYPTSETUP);
        assert_eq!(cmd.get_current_dir(), None, "the chdir is the child's own, after its chroot");
        // The filesystem tools: the same root and directory, no environment at all.
        let fsck = tool(E2FSCK, Path::new("/"), Path::new("/run"));
        assert_eq!(fsck.get_envs().count(), 0);
        assert_eq!(fsck.get_args().count(), 0);
        assert_eq!(fsck.get_current_dir(), Some(Path::new("/run")));
    }

    #[test]
    fn a_new_disk_passphrase_is_eight_printable_ascii_characters_or_more() {
        assert_eq!(new_passphrase_refusal(b"open sesame now"), None);
        assert_eq!(new_passphrase_refusal(b"8 chars!"), None, "exactly eight");
        assert_eq!(new_passphrase_refusal(b" ~!@#$%^&*()_+{}|:\"<>?`-=[]\\;',./"), None, "every punctuation mark and the space");
        assert_eq!(new_passphrase_refusal(&[b'x'; PASSPHRASE_MAX_BYTES]), None, "the longest");
        assert!(new_passphrase_refusal(b"7 chars").is_some_and(|why| why.contains("at least 8")));
        assert!(new_passphrase_refusal(&[b'x'; PASSPHRASE_MAX_BYTES + 1]).is_some_and(|why| why.contains("at most 512")));
        for bad in ["caf\u{e9} au lait".as_bytes(), b"tab\there ok", b"line\nbreak", b"del\x7fete it"] {
            assert!(new_passphrase_refusal(bad).is_some_and(|why| why.contains("printable ASCII")), "{bad:?}");
        }
    }

    #[test]
    fn the_status_says_encrypted_for_two_mappings_and_names_any_other_mix() {
        let root = std::env::temp_dir().join(format!("embra-boot-luks-status-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for (dev, name) in [("dm-0", "embra-state"), ("dm-1", "embra-data")] {
            std::fs::create_dir_all(root.join("class/block").join(dev).join("dm")).unwrap();
            std::fs::write(root.join("class/block").join(dev).join("dm/name"), format!("{name}\n")).unwrap();
            std::fs::write(root.join("class/block").join(dev).join("dm/uuid"), format!("CRYPT-LUKS2-00ff-{name}\n")).unwrap();
        }
        let both = "/dev/mapper/embra-state /embra/state ext4 rw 0 0\n/dev/mapper/embra-data /embra/data ext4 rw 0 0\n";
        let (s, d) = (mount_is_encrypted(both, &root, "/embra/state"), mount_is_encrypted(both, &root, "/embra/data"));
        assert_eq!((s, d), (Some(true), Some(true)));
        assert_eq!(encryption_word(s, d), "encrypted");
        let plain = "/dev/vda4 /embra/state ext4 rw 0 0\n/dev/vda5 /embra/data ext4 rw 0 0\n";
        assert_eq!(encryption_word(mount_is_encrypted(plain, &root, "/embra/state"), mount_is_encrypted(plain, &root, "/embra/data")), "not encrypted");
        let mixed = "/dev/mapper/embra-state /embra/state ext4 rw 0 0\n/dev/vda5 /embra/data ext4 rw 0 0\n";
        assert_eq!(encryption_word(mount_is_encrypted(mixed, &root, "/embra/state"), mount_is_encrypted(mixed, &root, "/embra/data")), "partly encrypted");
        let tmpfs = "tmpfs /embra/state tmpfs rw 0 0\n";
        assert_eq!(mount_is_encrypted(tmpfs, &root, "/embra/data"), None);
        assert_eq!(encryption_word(mount_is_encrypted(tmpfs, &root, "/embra/state"), None), "unknown");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn exit_two_is_a_wrong_passphrase_three_is_memory_and_the_rest_a_failure() {
        assert_eq!(outcome(Some(0)), Outcome::Ok);
        assert_eq!(outcome(Some(2)), Outcome::WrongPassphrase);
        assert_eq!(outcome(Some(3)), Outcome::OutOfMemory);
        assert_eq!(outcome(Some(5)), Outcome::Busy);
        assert_eq!(outcome(Some(1)), Outcome::Failed(Some(1)));
        assert_eq!(outcome(Some(4)), Outcome::Failed(Some(4)));
        assert_eq!(outcome(None), Outcome::Failed(None));
    }
}
