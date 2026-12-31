//! The disk layout the image is built with (`buildroot/board/embraos/layout.sh`):
//! the sizes the installer lays a disk out with, in order, and the smallest
//! disk that holds them. The constants here equal layout.sh's; a test reads
//! the file. An installed disk gives DATA the rest of the disk, so only the
//! image's DATA size bounds the smallest disk.

use crate::slot::PARTITION_NAMES;

pub const ESP_MIB: u64 = 64;
/// Each OS slot as the installer lays it out. An installed disk keeps the
/// slots it was installed with: the updater reads a slot's own size
/// (`partitions::size_bytes`), never this.
pub const SLOT_MIB: u64 = 4096;
pub const STATE_MIB: u64 = 256;
/// The image's DATA; an installed disk's DATA is the rest of the disk.
pub const DATA_MIB: u64 = 4096;
/// The image: 1 MiB in front, the partitions, 1 MiB holding the backup GPT.
pub const IMAGE_MIB: u64 = 1 + ESP_MIB + 2 * SLOT_MIB + STATE_MIB + DATA_MIB + 1;
/// The smallest disk the installer writes: the image's size.
pub const MIN_DISK_MIB: u64 = IMAGE_MIB;

/// What an install of a native model, an uploaded backup and a snapshot
/// leave free on DATA, and what the swarm's service needs there to go on
/// storing.
pub const DATA_RESERVE_MIB: u64 = 256;
/// What DATA has to have free for a database to take something new
/// (`--min-free-mb`): room for what it has taken already, in its buffers and
/// its compactions, so that it never meets a full disk. Under the reserve, or
/// what fills DATA up to that would stop the database with it.
pub const DATABASE_FLOOR_MIB: u64 = 128;
const _: () = assert!(2 * DATABASE_FLOOR_MIB <= DATA_RESERVE_MIB);

pub const MIB: u64 = 1024 * 1024;

/// Where each partition starts, in MiB from the disk's start: 1 MiB in
/// front, then the partitions in order (DATA last, to the end of the disk).
pub fn planned_starts_mib() -> [u64; 5] {
    let esp = 1;
    let a = esp + ESP_MIB;
    let b = a + SLOT_MIB;
    let state = b + SLOT_MIB;
    let data = state + STATE_MIB;
    [esp, a, b, state, data]
}

/// The device of partition `n` of `disk`: `sda` → `sda1`, `nvme0n1` →
/// `nvme0n1p1` (a `p` when the disk's name ends in a digit).
pub fn partition_dev(disk: &str, n: u32) -> String {
    if disk.ends_with(|c: char| c.is_ascii_digit()) { format!("{disk}p{n}") } else { format!("{disk}{n}") }
}

/// sgdisk's type codes: the EFI System Partition and Linux filesystem data.
const ESP_TYPE: &str = "ef00";
const LINUX_TYPE: &str = "8300";

/// The arguments that lay the five partitions out on `disk` with sgdisk, 1 MiB
/// aligned (`-a`, which counts in the disk's own sectors of `sector` bytes),
/// in layout.sh's order and sizes, DATA to the end (`-n 5:0:0`): the starts
/// are [`planned_starts_mib`]'s on every disk. `sgdisk --zap-all <disk>`
/// goes first, separately.
pub fn sgdisk_create_args(disk: &str, sector: u64) -> Vec<String> {
    let sizes: [Option<u64>; 5] = [Some(ESP_MIB), Some(SLOT_MIB), Some(SLOT_MIB), Some(STATE_MIB), None];
    let mut args = vec!["-a".to_string(), (MIB / sector).to_string()];
    for (i, (name, size)) in PARTITION_NAMES.iter().zip(sizes).enumerate() {
        let n = i + 1;
        let end = size.map(|m| format!("+{m}M")).unwrap_or_else(|| "0".to_string());
        args.push("-n".to_string());
        args.push(format!("{n}:0:{end}"));
        args.push("-t".to_string());
        args.push(format!("{n}:{}", if n == 1 { ESP_TYPE } else { LINUX_TYPE }));
        args.push("-c".to_string());
        args.push(format!("{n}:{name}"));
    }
    args.push(disk.to_string());
    args
}

/// The arguments that make the ESP's FAT16 on `part`, a partition of a disk
/// with sectors of `sector` bytes. mkfs.fat takes a number of sectors for a
/// cluster, four of them for this size: 2 KiB where a sector has 512 bytes.
/// Where it has 4096 the ESP comes to about as many clusters as a FAT16 has
/// at the least, and the geometry a disk reports decides on which side: on
/// QEMU's virtio disk mkfs.fat refuses. A cluster is one sector there.
pub fn esp_format_args(part: &str, sector: u64) -> Vec<String> {
    let mut args = vec!["-F".to_string(), "16".to_string()];
    if sector > 512 {
        args.extend(["-s".to_string(), "1".to_string()]);
    }
    args.extend(["-n".to_string(), "ESP".to_string(), part.to_string()]);
    args
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    /// layout.sh's sizes in MiB, by its own rule (`embraos_mib`).
    fn mib(size: &str) -> u64 {
        let (n, unit) = size.split_at(size.len() - 1);
        let n: u64 = n.parse().expect("a number");
        match unit {
            "G" => n * 1024,
            "M" => n,
            "K" => n.div_ceil(1024),
            other => panic!("not a size unit: {other}"),
        }
    }

    fn setting(layout: &str, key: &str) -> String {
        layout
            .lines()
            .find_map(|l| l.strip_prefix(&format!("{key}=")))
            .unwrap_or_else(|| panic!("{key} in layout.sh"))
            .split('#')
            .next()
            .unwrap()
            .trim()
            .trim_matches('"')
            .to_string()
    }

    #[test]
    fn the_layout_constants_are_the_ones_layout_sh_declares() {
        let board = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../buildroot/board/embraos");
        let layout = std::fs::read_to_string(board.join("layout.sh")).expect("layout.sh");
        assert_eq!(mib(&setting(&layout, "EMBRAOS_ESP_SIZE")), ESP_MIB);
        assert_eq!(mib(&setting(&layout, "EMBRAOS_SLOT_SIZE")), SLOT_MIB);
        assert_eq!(mib(&setting(&layout, "EMBRAOS_STATE_SIZE")), STATE_MIB);
        assert_eq!(mib(&setting(&layout, "EMBRAOS_DATA_SIZE")), DATA_MIB);
        assert_eq!(IMAGE_MIB, 1 + ESP_MIB + 2 * SLOT_MIB + STATE_MIB + DATA_MIB + 1, "layout.sh's own formula");
    }

    #[test]
    fn the_planned_starts_follow_the_layout_and_a_partition_is_named_after_its_disk() {
        assert_eq!(planned_starts_mib(), [1, 65, 4161, 8257, 8513]);
        assert_eq!((IMAGE_MIB, MIN_DISK_MIB), (12610, 12610), "the image and the smallest disk the installer takes");
        assert_eq!(partition_dev("sda", 1), "sda1");
        assert_eq!(partition_dev("vda", 5), "vda5");
        assert_eq!(partition_dev("nvme0n1", 2), "nvme0n1p2");
        assert_eq!(partition_dev("mmcblk0", 5), "mmcblk0p5");
    }

    #[test]
    fn the_sgdisk_arguments_name_the_five_partitions_in_order_with_data_to_the_end() {
        assert_eq!(sgdisk_create_args("/dev/sda", 4096)[..2], ["-a", "256"], "a MiB, in sectors of 4096 bytes");
        let args = sgdisk_create_args("/dev/sda", 512);
        let names: Vec<&str> = args.iter().filter_map(|a| a.split_once(':').filter(|(n, _)| n.len() == 1).map(|(_, v)| v)).filter(|v| v.chars().all(|c| c.is_ascii_alphabetic() || c == '_')).collect();
        assert_eq!(names, PARTITION_NAMES.to_vec());
        assert_eq!(args[..2], ["-a", "2048"]);
        assert!(args.windows(2).any(|w| w == ["-n", "1:0:+64M"]));
        assert!(args.windows(2).any(|w| w == ["-t", "1:ef00"]));
        assert!(args.windows(2).any(|w| w == ["-n".to_string(), format!("2:0:+{SLOT_MIB}M")]));
        assert!(args.windows(2).any(|w| w == ["-n", "5:0:0"]), "DATA takes the rest");
        assert_eq!(args.last().map(String::as_str), Some("/dev/sda"));
    }

    /// FAT16 has between 4085 and 65524 clusters, and mkfs.fat refuses to
    /// make one that has not. Its own choice for an ESP of this size is four
    /// sectors to a cluster.
    #[test]
    fn the_esp_is_a_fat16_whatever_the_disks_sectors_are() {
        assert_eq!(esp_format_args("/dev/sda1", 512), ["-F", "16", "-n", "ESP", "/dev/sda1"]);
        assert_eq!(esp_format_args("/dev/sda1", 4096), ["-F", "16", "-s", "1", "-n", "ESP", "/dev/sda1"]);
        for sector in [512, 4096] {
            let args = esp_format_args("/dev/sda1", sector);
            let asked = args.iter().position(|a| a == "-s").map_or(4, |at| args[at + 1].parse::<u64>().unwrap());
            let clusters = ESP_MIB * MIB / (sector * asked);
            // The tables, the root directory and the reserved sectors take
            // some of them.
            assert!((4085 + 200..=65524).contains(&clusters), "{sector}: {clusters}");
        }
    }
}
