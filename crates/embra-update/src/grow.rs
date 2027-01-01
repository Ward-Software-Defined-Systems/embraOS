//! `embra-update grow-data`: DATA takes the rest of its disk.
//!
//! An installed disk, or a VM disk enlarged after the fact, has free space
//! after DATA, the last partition. At every normal boot, before the
//! services (embrad runs this with the database stopped), the partition is
//! grown in place when at least a gibibyte follows it: sgdisk moves the
//! backup GPT to the disk's end and writes the entry again from the same
//! start to the last usable sector, the kernel is told the new length
//! (`BLKPG_RESIZE_PARTITION`, which works on a mounted partition), and what
//! lies on the partition follows: an encrypted DATA's mapping, then the
//! filesystem, online.
//!
//! A growth that ends between the table and the filesystem (a step that
//! failed, a power cut) leaves a partition that reaches the disk's end under
//! a filesystem of the old size, with nothing after it that would show. So
//! every boot holds the filesystem's own size against the partition's and
//! takes up the steps that are left. One line says what happened; nothing is
//! said when there is nothing to do, and a failure is a line on the consoles
//! and a normal boot: the filesystem that was there is still there.
//!
//! sgdisk counts in the disk's own sectors, of 512 or of 4096 bytes; sysfs
//! counts in 512 bytes whatever the disk's are. So the start that is written
//! is the one sgdisk names, held against the kernel's in bytes, and the
//! entry sgdisk would write is read before it is written.

use std::io::{Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use embra_boot::{disks, luks, partitions};

use crate::console::Operator;
use crate::Outcome;

/// The whole disks, each partition a directory under its disk.
const SYS_BLOCK: &str = "/sys/block";

/// The least free run after DATA worth a growth: smaller tails are the
/// rounding of a disk's size, not an enlarged disk.
pub const MIN_GAIN_BYTES: u64 = 1 << 30;

/// The most that DATA's filesystem leaves of its partition where it fills
/// it: a LUKS2 header (16 MiB, 32 while an encryption makes room for one)
/// and the last block group, which mke2fs drops when it is too small. A
/// growth adds [`MIN_GAIN_BYTES`] at least, so one that was cut leaves more.
const SLACK_BYTES: u64 = MIN_GAIN_BYTES / 2;

/// The growth to make, from a partition's geometry; `None` when DATA is
/// not the last partition or less than `min_gain` follows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    pub disk: String,
    pub number: u32,
    pub start_sectors: u64,
    pub old_len_sectors: u64,
    pub gain_sectors: u64,
}

impl Plan {
    /// What DATA has free for files after it that it had not before. ext4
    /// keeps the rest: a sixty-fourth for its inodes and a twentieth for
    /// root, as `mke2fs` makes the filesystem and a growth goes on with it.
    pub fn for_files(&self) -> u64 {
        self.gain_sectors * 512 / 100 * 93
    }
}

pub fn plan(g: &disks::Geometry, min_gain: u64) -> Option<Plan> {
    if !g.last {
        return None;
    }
    let gain = g.free_after_sectors();
    if gain * 512 < min_gain {
        return None;
    }
    Some(Plan {
        disk: g.disk.clone(),
        number: g.number,
        start_sectors: g.start_sectors,
        old_len_sectors: g.len_sectors,
        gain_sectors: gain,
    })
}

/// A partition's first and last sector as `sgdisk -i <n>` prints them
/// ("First sector: 4851712 (at 2.3 GiB)"), in the disk's own sectors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Entry {
    pub first: u64,
    pub last: u64,
}

impl Entry {
    pub fn from_info(info: &str) -> Option<Entry> {
        let sector = |what: &str| -> Option<u64> {
            info.lines().find_map(|l| l.trim().strip_prefix(what))?.split_whitespace().next()?.parse().ok()
        };
        Some(Entry { first: sector("First sector:")?, last: sector("Last sector:")? })
    }
}

/// sgdisk's arguments that write DATA's entry again, from `first` to the
/// last usable sector, name and type kept: the backup GPT goes to the disk's
/// end first (`-e`), and the start is taken as it is given (`-a 1`).
fn entry_args(number: u32, first: u64) -> Vec<String> {
    let name = format!("{number}:{}", embra_boot::slot::DATA_PARTITION);
    ["-e", "-a", "1", "-d", &number.to_string(), "-n", &format!("{number}:{first}:0"), "-c", &name, "-t", &format!("{number}:8300")].map(str::to_string).to_vec()
}

/// Where a growth of the partition ended.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Cut {
    /// Before the table was written: the partition is as it was.
    Untouched(String),
    /// The table holds the longer entry and the kernel has the old length,
    /// which it has until the next boot.
    InTheTable(String),
}

/// The table and the kernel: `sgdisk` runs the tool on the disk with these
/// arguments, `tell` gives the kernel the partition's start and length in
/// bytes, and `sector` is the disk's own.
fn grow_partition(
    p: &Plan,
    sector: u64,
    sgdisk: &mut dyn FnMut(&[String]) -> Result<String, String>,
    tell: &mut dyn FnMut(u64, u64) -> Result<(), String>,
) -> Result<(), Cut> {
    let mut read = |before: &[String]| -> Result<Entry, String> {
        let mut args = before.to_vec();
        args.extend(["-i".to_string(), p.number.to_string()]);
        Entry::from_info(&sgdisk(&args)?).ok_or_else(|| format!("sgdisk names no first and last sector of partition {}", p.number))
    };
    let now = read(&[]).map_err(Cut::Untouched)?;
    let (tools, kernels) = (now.first * sector, p.start_sectors * 512);
    if tools != kernels {
        return Err(Cut::Untouched(format!("sgdisk has DATA begin at byte {tools} of the disk and the kernel at byte {kernels}")));
    }
    let write = entry_args(p.number, now.first);
    // Made in memory and shown (`-P`), before it is made on the disk.
    let mut pretended = vec!["-P".to_string()];
    pretended.extend_from_slice(&write);
    let would = read(&pretended).map_err(Cut::Untouched)?;
    if would.first != now.first || would.last <= now.last {
        return Err(Cut::Untouched(format!("sgdisk would write DATA from sector {} to {}, where it is from {} to {}", would.first, would.last, now.first, now.last)));
    }
    let written = sgdisk(&write);
    let then = Entry::from_info(&sgdisk(&["-i".to_string(), p.number.to_string()]).unwrap_or_default());
    match (written, then) {
        (Ok(_), Some(then)) if then == would => tell(then.first * sector, (then.last + 1 - then.first) * sector).map_err(Cut::InTheTable),
        (Ok(_), _) => Err(Cut::InTheTable("the entry does not read back as it was to be written".to_string())),
        (Err(e), then) if then == Some(now) => Err(Cut::Untouched(e)),
        (Err(e), _) => Err(Cut::InTheTable(e)),
    }
}

/// What DATA takes of its disk, in bytes: its partition, the mapping over it
/// where it is encrypted, and the filesystem by its own superblock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Sizes {
    partition: u64,
    mapping: Option<u64>,
    filesystem: u64,
}

fn leaves_room(held: u64, device: u64) -> bool {
    device.saturating_sub(held) > SLACK_BYTES
}

/// What the command works on: this machine's DATA, and a test's.
trait Data {
    fn geometry(&mut self) -> Result<disks::Geometry, String>;
    fn grow_partition(&mut self, plan: &Plan) -> Result<(), Cut>;
    fn sizes(&mut self) -> Result<Sizes, String>;
    fn grow_mapping(&mut self) -> Result<(), String>;
    fn grow_filesystem(&mut self) -> Result<(), String>;
}

/// What lies on the partition, grown to its end: the mapping, then the
/// filesystem. `None` where the filesystem fills it already, which is every
/// boot but one after a growth, this boot's or one that was cut; else its
/// sizes before and after.
fn fill(data: &mut dyn Data) -> Result<Option<(Sizes, Sizes)>, String> {
    let before = data.sizes()?;
    if !leaves_room(before.filesystem, before.partition) {
        return Ok(None);
    }
    if before.mapping.is_some_and(|mapping| leaves_room(mapping, before.partition)) {
        data.grow_mapping()?;
    }
    data.grow_filesystem()?;
    let after = data.sizes()?;
    if leaves_room(after.filesystem, after.partition) {
        return Err(format!("the filesystem takes {} of its partition's {}", gib(after.filesystem), gib(after.partition)));
    }
    Ok(Some((before, after)))
}

fn gib(bytes: u64) -> String {
    format!("{:.1} GiB", bytes as f64 / (1u64 << 30) as f64)
}

/// The command. `Done` and silent when there is nothing to grow (every boot
/// but the one after a disk grew); `Nothing` when DATA cannot be found or
/// read, a line and `Failed` when a step failed.
pub fn grow_data_command(op: &mut Operator) -> Outcome {
    let Some(data) = partitions::find_partition_beside_root(embra_boot::slot::DATA_PARTITION) else {
        return Outcome::Nothing("no DATA partition by name; nothing to grow".into());
    };
    let node = data.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    grow_data(&mut Real { node }, op)
}

fn grow_data(data: &mut dyn Data, op: &mut Operator) -> Outcome {
    let geometry = match data.geometry() {
        Ok(g) => g,
        Err(e) => return Outcome::Nothing(format!("DATA's geometry could not be read: {e}")),
    };
    let plan = plan(&geometry, MIN_GAIN_BYTES);
    if let Some(p) = &plan {
        op.line(&format!("DATA: {} follow it on {}; growing the partition to the disk's end", gib(p.gain_sectors * 512), p.disk));
        match data.grow_partition(p) {
            Ok(()) => {}
            Err(Cut::Untouched(e)) => {
                op.line(&format!("DATA was not grown ({e}); the partition is as it was"));
                return Outcome::Failed(e);
            }
            Err(Cut::InTheTable(e)) => {
                op.line(&format!("DATA's partition reaches the disk's end in the table and not in the running kernel ({e}); its filesystem follows at the next boot"));
                return Outcome::Failed(e);
            }
        }
    }
    match (fill(data), plan) {
        // The usual boot: nothing to say, nothing for embrad to log.
        (Ok(None), None) => Outcome::Done,
        (Ok(filled), Some(p)) => {
            let new = filled.map(|(_, after)| after.partition).unwrap_or((p.old_len_sectors + p.gain_sectors) * 512);
            op.line(&format!("DATA grew from {} to {} on {}: the disk's end", gib(p.old_len_sectors * 512), gib(new), p.disk));
            Outcome::Done
        }
        (Ok(Some((before, after))), None) => {
            op.line(&format!("DATA's filesystem grew from {} to {}: a growth of its partition had ended before it", gib(before.filesystem), gib(after.filesystem)));
            Outcome::Done
        }
        (Err(e), grown) => {
            let line = match grown {
                Some(p) => format!("DATA's partition reaches the end of {} and its filesystem does not ({e}); the next boot tries again", p.disk),
                None => format!("DATA's filesystem does not fill its partition, and it was not grown ({e}); the next boot tries again"),
            };
            op.line(&line);
            Outcome::Failed(e)
        }
    }
}

fn tool(candidates: &[&str]) -> Result<PathBuf, String> {
    candidates
        .iter()
        .map(PathBuf::from)
        .find(|p| p.exists())
        .ok_or_else(|| format!("{} is not in this image", candidates[0]))
}

fn run(command: &mut Command, what: &str) -> Result<String, String> {
    let out = command.stdin(Stdio::null()).output().map_err(|e| format!("{what} could not be run: {e}"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        let last = err.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("").trim().to_string();
        return Err(format!("{what} failed ({}): {last}", out.status));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// DATA of this machine: the kernel's name of its partition (`vda5`).
struct Real {
    node: String,
}

impl Real {
    /// The mapping open over DATA (its name, for `cryptsetup resize`, which
    /// needs no passphrase: embra-init opens the mappings with
    /// `--disable-keyring`, so the key is in the table).
    fn mapping(&self) -> Option<String> {
        luks::mapping_over_in(Path::new("/sys"), &self.node)
    }
}

/// The device whose filesystem resize2fs grows: the mapping's, or the
/// partition's on a machine that is not encrypted.
fn filesystem_device(node: &str, mapping: Option<&str>) -> PathBuf {
    match mapping {
        Some(name) => Path::new("/dev/mapper").join(name),
        None => Path::new("/dev").join(node),
    }
}

/// A block device's size: where its end is.
fn device_bytes(device: &Path) -> Result<u64, String> {
    std::fs::File::open(device).and_then(|mut f| f.seek(SeekFrom::End(0))).map_err(|e| format!("{}: {e}", device.display()))
}

impl Data for Real {
    fn geometry(&mut self) -> Result<disks::Geometry, String> {
        disks::geometry_in(Path::new(SYS_BLOCK), &self.node).map_err(|e| e.to_string())
    }

    fn grow_partition(&mut self, p: &Plan) -> Result<(), Cut> {
        let sgdisk = tool(&["/usr/sbin/sgdisk", "/sbin/sgdisk", "/usr/bin/sgdisk"]).map_err(Cut::Untouched)?;
        tool(RESIZE2FS).map_err(Cut::Untouched)?;
        let sector = disks::logical_sector_in(Path::new(SYS_BLOCK), &p.disk).map_err(|e| Cut::Untouched(e.to_string()))?;
        let disk = format!("/dev/{}", p.disk);
        grow_partition(
            p,
            sector,
            &mut |args| run(Command::new(&sgdisk).args(args).arg(&disk), &format!("sgdisk {} {disk}", args.join(" "))),
            &mut |start, len| blkpg_resize(&disk, p.number, start, len),
        )
    }

    fn sizes(&mut self) -> Result<Sizes, String> {
        let mapping = self.mapping();
        let device = filesystem_device(&self.node, mapping.as_deref());
        let first = luks::first_bytes(&device).map_err(|e| format!("{}: {e}", device.display()))?;
        Ok(Sizes {
            partition: device_bytes(&Path::new("/dev").join(&self.node))?,
            mapping: if mapping.is_some() { Some(device_bytes(&device)?) } else { None },
            filesystem: luks::ext4_bytes(&first).ok_or_else(|| format!("{} holds no ext4 filesystem", device.display()))?,
        })
    }

    fn grow_mapping(&mut self) -> Result<(), String> {
        let Some(name) = self.mapping() else { return Ok(()) };
        run(&mut luks::command(Path::new("/"), Path::new("/run"), &["resize", &name]), &format!("cryptsetup resize {name}")).map(|_| ())
    }

    fn grow_filesystem(&mut self) -> Result<(), String> {
        let resize2fs = tool(RESIZE2FS)?;
        let device = filesystem_device(&self.node, self.mapping().as_deref());
        run(Command::new(resize2fs).arg(&device), &format!("resize2fs {}", device.display())).map(|_| ())
    }
}

const RESIZE2FS: &[&str] = &["/sbin/resize2fs", "/usr/sbin/resize2fs"];

/// `BLKPG` with `BLKPG_RESIZE_PARTITION` on the whole disk: the in-core
/// partition takes the new length. `<linux/blkpg.h>`; libc has neither the
/// request nor the structures.
#[cfg(target_os = "linux")]
fn blkpg_resize(disk_dev: &str, number: u32, start_bytes: u64, len_bytes: u64) -> Result<(), String> {
    use std::os::unix::io::AsRawFd;
    const BLKPG: libc::c_ulong = 0x1269;
    const BLKPG_RESIZE_PARTITION: libc::c_int = 3;
    #[repr(C)]
    struct BlkpgPartition {
        start: libc::c_longlong,
        length: libc::c_longlong,
        pno: libc::c_int,
        devname: [u8; 64],
        volname: [u8; 64],
    }
    #[repr(C)]
    struct BlkpgIoctlArg {
        op: libc::c_int,
        flags: libc::c_int,
        datalen: libc::c_int,
        data: *mut libc::c_void,
    }
    let f = std::fs::OpenOptions::new().read(true).write(true).open(disk_dev).map_err(|e| format!("{disk_dev}: {e}"))?;
    let mut part = BlkpgPartition {
        start: start_bytes as libc::c_longlong,
        length: len_bytes as libc::c_longlong,
        pno: number as libc::c_int,
        devname: [0; 64],
        volname: [0; 64],
    };
    let mut arg = BlkpgIoctlArg {
        op: BLKPG_RESIZE_PARTITION,
        flags: 0,
        datalen: std::mem::size_of::<BlkpgPartition>() as libc::c_int,
        data: (&mut part as *mut BlkpgPartition).cast(),
    };
    // SAFETY: the two structures are the kernel's, laid out as repr(C), and
    // live for the call; the descriptor is the open disk's.
    let r = unsafe { libc::ioctl(f.as_raw_fd(), BLKPG as _, &mut arg as *mut BlkpgIoctlArg) };
    if r == -1 {
        return Err(format!("BLKPG resize of {disk_dev} partition {number}: {}", std::io::Error::last_os_error()));
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn blkpg_resize(_disk_dev: &str, _number: u32, _start_bytes: u64, _len_bytes: u64) -> Result<(), String> {
    Err("BLKPG is Linux's".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    const GIB: u64 = 1 << 30;

    fn geometry(len: u64, disk: u64, last: bool) -> disks::Geometry {
        disks::Geometry { disk: "vda".into(), partition: "vda5".into(), number: 5, start_sectors: 4_851_712, len_sectors: len, disk_sectors: disk, last }
    }

    /// The disk as installed grows nothing; a gibibyte after DATA does; a
    /// partition after DATA stops it.
    #[test]
    fn grow_data_does_nothing_without_a_gigabyte_after_data() {
        let start = 4_851_712u64;
        let disk40 = 83_886_080u64;
        assert_eq!(plan(&geometry(disk40 - 33 - start, disk40, true), MIN_GAIN_BYTES), None, "as installed");
        let half = (1u64 << 29) / 512;
        assert_eq!(plan(&geometry(disk40 - 33 - start, disk40 + half, true), MIN_GAIN_BYTES), None, "half a gibibyte is rounding");
        let disk60 = 125_829_120u64;
        let p = plan(&geometry(disk40 - 33 - start, disk60, true), MIN_GAIN_BYTES).expect("20 GiB after DATA");
        assert_eq!((p.number, p.start_sectors, p.gain_sectors), (5, start, disk60 - disk40));
        assert_eq!(plan(&geometry(disk40 - 33 - start, disk60, false), MIN_GAIN_BYTES), None, "something after DATA");
    }

    #[test]
    fn an_entry_is_read_from_sgdisk_info() {
        let info = "Partition GUID code: 0FC63DAF-8483-4772-8E79-3D69D8477DE4 (Linux filesystem)\nPartition unique GUID: ...\nFirst sector: 4851712 (at 2.3 GiB)\nLast sector: 125829086 (at 60.0 GiB)\nPartition size: 120977375 sectors (57.7 GiB)\nAttribute flags: 0000000000000000\nPartition name: 'data'\n";
        assert_eq!(Entry::from_info(info), Some(Entry { first: 4_851_712, last: 125_829_086 }));
        assert_eq!(Entry::from_info("Partition #5 does not exist."), None);
        assert_eq!(Entry::from_info("First sector: 4851712 (at 2.3 GiB)"), None, "half an answer is none");
    }

    /// A stand-in for sgdisk on a disk whose fifth entry is `entry` and
    /// whose last usable sector is `usable`: it reads the arguments as the
    /// tool does, prints the entry for `-i`, writes nothing under `-P`, and
    /// takes a bare number for a sector of the disk's own.
    struct Table {
        entry: Entry,
        usable: u64,
        /// The start the tool would write in place of the one it was given.
        moves: Option<u64>,
        /// A write that fails, and whether the entry was changed by then.
        fails: Option<bool>,
        written: Vec<Entry>,
    }

    impl Table {
        fn run(&mut self, args: &[String]) -> Result<String, String> {
            let mut entry = self.entry;
            if let Some(at) = args.iter().position(|a| a == "-n") {
                let spec: Vec<&str> = args[at + 1].split(':').collect();
                assert_eq!((spec[0], spec[2]), ("5", "0"), "DATA's own entry, to the end");
                let first: u64 = spec[1].parse().unwrap();
                if first > self.usable {
                    return Err(format!("Could not create partition 5 from {first} to {}", self.usable));
                }
                entry = Entry { first: self.moves.unwrap_or(first), last: self.usable };
                assert!(args.windows(2).any(|w| w == ["-c", "5:data"]) && args.windows(2).any(|w| w == ["-t", "5:8300"]), "{args:?}");
                assert!(args.windows(2).any(|w| w == ["-a", "1"]), "the start is not moved to an alignment");
                assert_eq!(args.iter().filter(|a| *a == "-e").count(), 1);
                if !args.contains(&"-P".to_string()) {
                    if self.fails != Some(false) {
                        self.entry = entry;
                        self.written.push(entry);
                    }
                    if self.fails.is_some() {
                        return Err("Unable to save backup partition table!".to_string());
                    }
                }
            }
            Ok(if args.contains(&"-i".to_string()) { format!("First sector: {} (at x)\nLast sector: {} (at y)\n", entry.first, entry.last) } else { String::new() })
        }
    }

    /// DATA at 8520 MiB on a disk of 40 GiB that has 100 now, in sectors of
    /// `sector` bytes: the plan by sysfs, and the table by the disk's own.
    fn enlarged(sector: u64) -> (Plan, Table) {
        const MIB: u64 = 1 << 20;
        let (start, old, new) = (8520 * MIB, 40 * GIB, 100 * GIB);
        let usable = |disk: u64| disk / sector - 34;
        let entry = Entry { first: start / sector, last: usable(old) };
        let p = Plan {
            disk: "vda".into(),
            number: 5,
            start_sectors: start / 512,
            old_len_sectors: (entry.last + 1 - entry.first) * sector / 512,
            gain_sectors: (new - old) / 512,
        };
        (p, Table { entry, usable: usable(new), moves: None, fails: None, written: Vec::new() })
    }

    /// What files get of a growth, measured with `mke2fs` and `resize2fs`
    /// from 4 GiB to 24 and to 250: 93.4 in a hundred. Counted whole, an
    /// upgrade was offered whose first boot had no room for its snapshot.
    #[test]
    fn a_growth_gives_files_less_than_it_adds() {
        let (p, _) = enlarged(512);
        assert_eq!((p.gain_sectors * 512, p.for_files()), (60 * GIB, 60 * GIB / 100 * 93));
    }

    /// The entry keeps its start whatever the disk's sectors are, and the
    /// kernel is told in bytes. What sgdisk would write is read first: an
    /// entry at another place is never written, and neither is one whose
    /// start the tool and the kernel do not agree on.
    #[test]
    fn a_growth_keeps_the_start_whatever_the_disks_sectors_are() {
        for sector in [512u64, 4096] {
            let (p, mut table) = enlarged(sector);
            let before = table.entry;
            let mut told = Vec::new();
            grow_partition(&p, sector, &mut |args| table.run(args), &mut |start, len| {
                told.push((start, len));
                Ok(())
            })
            .unwrap();
            assert_eq!(table.entry, Entry { first: before.first, last: table.usable }, "{sector}");
            assert_eq!(table.written.len(), 1, "one write of the table");
            assert_eq!(told, [(p.start_sectors * 512, (table.usable + 1 - before.first) * sector)], "{sector}: in bytes");
        }
        let nothing = |sector: u64, change: &dyn Fn(&mut Plan, &mut Table)| -> String {
            let (mut p, mut table) = enlarged(sector);
            change(&mut p, &mut table);
            let before = table.entry;
            let outcome = grow_partition(&p, sector, &mut |args| table.run(args), &mut |_, _| panic!("the kernel is told nothing"));
            assert!(table.written.is_empty() && table.entry == before, "nothing is written");
            match outcome {
                Err(Cut::Untouched(why)) => why,
                other => panic!("{other:?}"),
            }
        };
        // The tool would move the start, or the end would not grow.
        assert!(nothing(4096, &|_, t| t.moves = Some(17_448_960)).starts_with("sgdisk would write DATA from sector 17448960 to "));
        assert!(nothing(512, &|_, t| t.usable = t.entry.last).starts_with("sgdisk would write DATA from sector "));
        // The two do not agree on where DATA begins.
        assert_eq!(
            nothing(4096, &|p, _| p.start_sectors = 8520 * 2048 / 8),
            format!("sgdisk has DATA begin at byte {} of the disk and the kernel at byte {}", 8520u64 << 20, (8520u64 << 20) / 8)
        );
    }

    /// Each end of a growth is told for what it left: the partition as it
    /// was, or an entry the kernel learns of at the next boot.
    #[test]
    fn a_growth_that_ends_on_the_way_is_told_by_what_it_left() {
        let run = |fails: Option<bool>, told: Result<(), String>| {
            let (p, mut table) = enlarged(512);
            table.fails = fails;
            grow_partition(&p, 512, &mut |args| table.run(args), &mut |_, _| told.clone())
        };
        let failed = "Unable to save backup partition table!".to_string();
        assert_eq!(run(Some(false), Ok(())), Err(Cut::Untouched(failed.clone())), "the entry reads as it did");
        assert_eq!(run(Some(true), Ok(())), Err(Cut::InTheTable(failed)), "it reads as it was to be");
        assert_eq!(run(None, Err("BLKPG: Device or resource busy".into())), Err(Cut::InTheTable("BLKPG: Device or resource busy".into())));
        assert_eq!(run(None, Ok(())), Ok(()));
    }

    /// DATA as a boot finds it, and what is done to it.
    struct Fake {
        geometry: disks::Geometry,
        partition: Result<(), Cut>,
        sizes: Sizes,
        /// What the filesystem's step answers; `Ok(false)` runs and grows nothing.
        filesystem: Result<bool, String>,
        done: Vec<&'static str>,
    }

    impl Data for Fake {
        fn geometry(&mut self) -> Result<disks::Geometry, String> {
            Ok(self.geometry.clone())
        }
        fn grow_partition(&mut self, plan: &Plan) -> Result<(), Cut> {
            self.done.push("partition");
            self.partition.clone()?;
            self.sizes.partition += plan.gain_sectors * 512;
            Ok(())
        }
        fn sizes(&mut self) -> Result<Sizes, String> {
            Ok(self.sizes)
        }
        fn grow_mapping(&mut self) -> Result<(), String> {
            self.done.push("mapping");
            self.sizes.mapping = Some(self.sizes.partition - (16 << 20));
            Ok(())
        }
        fn grow_filesystem(&mut self) -> Result<(), String> {
            self.done.push("filesystem");
            if self.filesystem.clone()? {
                self.sizes.filesystem = self.sizes.mapping.unwrap_or(self.sizes.partition) - (2 << 20);
            }
            Ok(())
        }
    }

    /// DATA of 32 GiB on its disk, `more` GiB after it, encrypted or not.
    fn fake(more: u64, encrypted: bool) -> Fake {
        let start = 4_851_712u64;
        let len = 32 * GIB / 512;
        let held = 32 * GIB - if encrypted { 16 << 20 } else { 0 };
        Fake {
            geometry: geometry(len, start + len + 33 + more * GIB / 512, true),
            partition: Ok(()),
            sizes: Sizes { partition: 32 * GIB, mapping: encrypted.then_some(held), filesystem: held - (2 << 20) },
            filesystem: Ok(true),
            done: Vec::new(),
        }
    }

    fn told(data: &mut Fake) -> (Outcome, String) {
        let mut op = Operator::scripted(&[]);
        let outcome = grow_data(data, &mut op);
        (outcome, op.transcript())
    }

    /// The partition, then the mapping over it, then the filesystem; an
    /// ordinary boot does nothing and says nothing.
    #[test]
    fn what_lies_on_the_partition_grows_after_it() {
        for encrypted in [false, true] {
            let mut data = fake(0, encrypted);
            assert!(matches!(told(&mut data), (Outcome::Done, said) if said.is_empty()));
            assert!(data.done.is_empty(), "{:?}", data.done);
            let mut data = fake(28, encrypted);
            let (outcome, said) = told(&mut data);
            assert!(matches!(outcome, Outcome::Done), "{said}");
            assert_eq!(data.done, if encrypted { vec!["partition", "mapping", "filesystem"] } else { vec!["partition", "filesystem"] });
            assert_eq!(said, "DATA: 28.0 GiB follow it on vda; growing the partition to the disk's end\nDATA grew from 32.0 GiB to 60.0 GiB on vda: the disk's end\n");
        }
        assert_eq!(filesystem_device("vda5", None), Path::new("/dev/vda5"), "not encrypted: the partition");
        assert_eq!(filesystem_device("vda5", Some("embra-data")), Path::new("/dev/mapper/embra-data"), "encrypted: the mapping");
    }

    /// A growth that a power cut or a failure ended after the table is taken
    /// up by the next boot, where nothing follows DATA any more, and each
    /// boot says what is left until it is done.
    #[test]
    fn a_growth_that_was_cut_is_taken_up_at_the_next_boot() {
        // The kernel read the longer entry, and embra-init opened the mapping over all of it.
        let cut = |encrypted: bool| {
            let mut data = fake(0, encrypted);
            data.sizes.partition = 60 * GIB;
            data.sizes.mapping = encrypted.then_some(60 * GIB - (16 << 20));
            data
        };
        for encrypted in [false, true] {
            let mut data = cut(encrypted);
            let (outcome, said) = told(&mut data);
            assert!(matches!(outcome, Outcome::Done), "{said}");
            assert_eq!(data.done, ["filesystem"], "what is left, and no more");
            assert_eq!(said, "DATA's filesystem grew from 32.0 GiB to 60.0 GiB: a growth of its partition had ended before it\n");
            data.done.clear();
            assert!(matches!(told(&mut data), (Outcome::Done, said) if said.is_empty()), "and the boot after it says nothing");
            assert!(data.done.is_empty());
        }
        let mut data = cut(false);
        data.filesystem = Err("resize2fs /dev/vda5 failed (exit status: 1): Read-only file system".into());
        let (outcome, said) = told(&mut data);
        assert!(matches!(outcome, Outcome::Failed(_)));
        assert_eq!(said, "DATA's filesystem does not fill its partition, and it was not grown (resize2fs /dev/vda5 failed (exit status: 1): Read-only file system); the next boot tries again\n");
        // A tool that says it is done and grew nothing is no growth.
        let mut data = cut(false);
        data.filesystem = Ok(false);
        assert!(matches!(told(&mut data), (Outcome::Failed(why), _) if why == "the filesystem takes 32.0 GiB of its partition's 60.0 GiB"));
    }

    /// The line names the step that failed: "as it was" is said of a
    /// partition that is.
    #[test]
    fn a_growth_that_failed_says_what_it_left() {
        let mut data = fake(28, false);
        data.partition = Err(Cut::Untouched("sgdisk is not in this image".into()));
        let (outcome, said) = told(&mut data);
        assert!(matches!(outcome, Outcome::Failed(_)));
        assert!(said.ends_with("DATA was not grown (sgdisk is not in this image); the partition is as it was\n"), "{said}");
        assert_eq!(data.done, ["partition"], "nothing after it");
        let mut data = fake(28, false);
        data.partition = Err(Cut::InTheTable("BLKPG: Device or resource busy".into()));
        let (_, said) = told(&mut data);
        assert!(said.ends_with("DATA's partition reaches the disk's end in the table and not in the running kernel (BLKPG: Device or resource busy); its filesystem follows at the next boot\n"), "{said}");
        assert_eq!(data.done, ["partition"]);
        let mut data = fake(28, true);
        data.filesystem = Err("resize2fs is not in this image".into());
        let (_, said) = told(&mut data);
        assert!(said.ends_with("DATA's partition reaches the end of vda and its filesystem does not (resize2fs is not in this image); the next boot tries again\n"), "{said}");
    }
}
