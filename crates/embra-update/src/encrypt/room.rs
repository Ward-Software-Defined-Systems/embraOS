//! Whether a forced shrink fits, read from dumpe2fs's listing of a volume
//! (`dumpe2fs <device>`) when resize2fs's own estimate refuses.
//!
//! resize2fs's estimate (`resize2fs -P`) runs high on a filesystem with
//! `flex_bg`: e2fsprogs 1.47 counts none of the first flex group's other
//! groups as room, about 1.9 GiB on DATA, and a DATA holding a native model
//! with more than a gibibyte free was refused. resize2fs refuses the shrink
//! itself on that estimate unless it is forced (`-f`); forced, it moves what
//! lies past the new end as it always does. This counts the room from the
//! block bitmaps instead, and takes only a cut that keeps every group but
//! the last as it is.

/// Free blocks a forced shrink leaves beyond what it moves: room for the
/// extent blocks a moved run can need, and more.
pub(super) const SPARE: u64 = 64 * 1024 * 1024;

/// Whether `resize2fs -f` can cut the filesystem the listing describes to
/// `target` bytes. The cut stays inside the last block group, which keeps
/// room for its own bookkeeping (resize2fs drops a last group smaller than
/// that, and moves the inodes it holds); and the free blocks before the cut
/// hold every block in use after it, with [`SPARE`] besides. A filesystem
/// with `bigalloc` or `meta_bg` is never cut this way. `Err`: a listing this
/// does not read, or a target past the filesystem's end.
pub(super) fn forced_fits(listing: &str, target: u64) -> Result<bool, String> {
    let fs = Listing::read(listing)?;
    if fs.features.iter().any(|f| *f == "bigalloc" || *f == "meta_bg") {
        return Ok(false);
    }
    let cut = target / fs.block_size;
    if cut >= fs.blocks {
        return Err(format!("a cut at block {cut} is not inside a filesystem of {} blocks", fs.blocks));
    }
    let last = fs.groups.last().ok_or("dumpe2fs listed no group")?;
    if last.last.checked_add(1) != Some(fs.blocks) {
        return Err(format!("dumpe2fs's last group ends at block {}, its block count is {}", last.last, fs.blocks));
    }
    // What a last group keeps (resize2fs's `adjust_fs_info`): its two bitmaps
    // and its inode table, a superblock's copy with the descriptors and their
    // reserve wherever one may stand, and 50 blocks.
    let descriptors = (fs.groups.len() as u64).saturating_mul(fs.descriptor_size).div_ceil(fs.block_size);
    let bookkeeping = [2, fs.inode_blocks, 1, descriptors, fs.reserved_gdt, 50].into_iter().fold(0, u64::saturating_add);
    if cut <= last.first || cut - last.first < bookkeeping {
        return Ok(false);
    }
    let free_after = last.free.iter().map(|&run| overlap(run, (cut, fs.blocks - 1))).fold(0, u64::saturating_add);
    let free = fs.groups.iter().flat_map(|g| &g.free).map(|&(a, b)| (b - a).saturating_add(1)).fold(0, u64::saturating_add);
    let in_use_after = (fs.blocks - cut).saturating_sub(free_after);
    let free_before = free.saturating_sub(free_after);
    Ok(free_before >= in_use_after.saturating_add(SPARE / fs.block_size))
}

/// How many blocks two ranges share, both ends included.
fn overlap((a, b): (u64, u64), (lo, hi): (u64, u64)) -> u64 {
    let (from, to) = (a.max(lo), b.min(hi));
    if from <= to { (to - from).saturating_add(1) } else { 0 }
}

/// A block group: its first and last block, and its free runs.
struct Group {
    first: u64,
    last: u64,
    free: Vec<(u64, u64)>,
}

/// What a listing says of a filesystem, as far as a cut needs it.
struct Listing<'a> {
    blocks: u64,
    block_size: u64,
    inode_blocks: u64,
    reserved_gdt: u64,
    descriptor_size: u64,
    features: Vec<&'a str>,
    groups: Vec<Group>,
}

impl<'a> Listing<'a> {
    fn read(text: &'a str) -> Result<Listing<'a>, String> {
        // The superblock's lines come before the first group's. One of them,
        // "Group descriptor size:", begins as a group's line does.
        let header: Vec<&str> = text.lines().take_while(|l| group_line(l).is_none()).collect();
        let field = |name: &str| header.iter().find_map(|l| l.strip_prefix(name)).map(str::trim);
        let number = |name: &str, default: Option<u64>| -> Result<u64, String> {
            match (field(name), default) {
                (Some(v), _) => v.parse().map_err(|_| format!("dumpe2fs's {name} {v:?} is no number")),
                (None, Some(d)) => Ok(d),
                (None, None) => Err(format!("dumpe2fs listed no {name}")),
            }
        };
        let block_size = number("Block size:", None)?;
        if !block_size.is_power_of_two() || !(1024..=65536).contains(&block_size) {
            return Err(format!("dumpe2fs's block size {block_size} is not one ext4 has"));
        }
        let features = field("Filesystem features:").ok_or("dumpe2fs listed no features")?.split_whitespace().collect();
        let mut groups: Vec<Group> = Vec::new();
        for line in text.lines().skip(header.len()) {
            if let Some((first, last)) = group_line(line) {
                groups.push(Group { first, last, free: Vec::new() });
            } else if let Some(runs) = line.trim_start().strip_prefix("Free blocks:") {
                let group = groups.last_mut().ok_or("a free run before any group")?;
                for run in runs.split(',').map(str::trim).filter(|r| !r.is_empty()) {
                    let (a, b) = run.split_once('-').unwrap_or((run, run));
                    let (Ok(a), Ok(b)) = (a.parse::<u64>(), b.parse::<u64>()) else {
                        return Err(format!("dumpe2fs's free run {run:?} is not one"));
                    };
                    if a > b || a < group.first || b > group.last {
                        return Err(format!("dumpe2fs's free run {run:?} is not inside its group"));
                    }
                    group.free.push((a, b));
                }
            }
        }
        Ok(Listing {
            blocks: number("Block count:", None)?,
            block_size,
            inode_blocks: number("Inode blocks per group:", None)?,
            reserved_gdt: number("Reserved GDT blocks:", Some(0))?,
            descriptor_size: number("Group descriptor size:", Some(32))?,
            features,
            groups,
        })
    }
}

/// A group's first line, `Group 31: (Blocks 1015808-1048575) …`: its first
/// and last block.
fn group_line(line: &str) -> Option<(u64, u64)> {
    let (number, rest) = line.strip_prefix("Group ")?.split_once(": (Blocks ")?;
    number.parse::<u64>().ok()?;
    let (first, last) = rest.split_once(')')?.0.split_once('-')?;
    let (first, last) = (first.parse().ok()?, last.parse().ok()?);
    (first <= last).then_some((first, last))
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIB: u64 = 1024 * 1024;
    const FLEX: &str = "has_journal ext_attr resize_inode dir_index filetype extent 64bit flex_bg sparse_super large_file metadata_csum";

    /// A listing of four groups of 32768 blocks of 4 KiB (512 MiB) in
    /// dumpe2fs's shape, each group with the free runs given.
    fn listing(features: &str, free: [&str; 4]) -> String {
        let mut text = format!(
            "dumpe2fs 1.47.3 (8-Jul-2025)\nFilesystem volume name:   DATA\nFilesystem features:      {features}\nBlock count:              131072\nReserved block count:     6553\nFree blocks:              4242\nFirst block:              0\nBlock size:               4096\nGroup descriptor size:    64\nReserved GDT blocks:      511\nBlocks per group:         32768\nInode blocks per group:   512\n\n"
        );
        for (i, runs) in free.iter().enumerate() {
            let first = i as u64 * 32768;
            text += &format!(
                "Group {i}: (Blocks {first}-{}) csum 0x1234 [ITABLE_ZEROED]\n  Block bitmap at 513 (+513)\n  Inode table at 545-1056 (+545)\n  42 free blocks, 8192 free inodes, 0 directories\n  Free blocks: {runs}\n  Free inodes: 1-8192\n",
                first + 32767
            );
        }
        text
    }

    const TARGET: u64 = 480 * MIB;

    #[test]
    fn a_free_end_with_room_before_it_is_cut() {
        assert_eq!(forced_fits(&listing(FLEX, ["1000-20000", "", "", "98304-131071"]), TARGET), Ok(true));
    }

    #[test]
    fn an_end_in_use_is_cut_when_the_free_blocks_before_it_take_it_with_64_mib_to_spare() {
        // 8192 blocks in use after the cut at 122880, and 16384 to spare: 24576 free before it.
        assert_eq!(forced_fits(&listing(FLEX, ["1000-25575", "", "", ""]), TARGET), Ok(true));
        assert_eq!(forced_fits(&listing(FLEX, ["1000-25574", "", "", ""]), TARGET), Ok(false), "one block short");
        // Single blocks and several runs count as dumpe2fs lists them.
        assert_eq!(forced_fits(&listing(FLEX, ["1000-25573, 30000", "32800", "", ""]), TARGET), Ok(true));
    }

    #[test]
    fn a_free_run_that_spans_the_cut_counts_on_each_side_of_it() {
        // 110000-125000: 12880 free before the cut, 2121 after it; 6071 in use after it.
        // With 10000 more free before it, 22880 take 6071 and 16384.
        assert_eq!(forced_fits(&listing(FLEX, ["1-10000", "", "", "110000-125000"]), TARGET), Ok(true));
        assert_eq!(forced_fits(&listing(FLEX, ["1-9000", "", "", "110000-125000"]), TARGET), Ok(false));
    }

    /// The four groups' listing with a last group that keeps `left` blocks
    /// after a cut of 32 MiB, and the bytes of that cut.
    fn last_group_left(left: u64) -> (String, u64) {
        let blocks = 98304 + 8192 + left;
        let text = listing(FLEX, ["1000-30000", "", "", ""])
            .replace("Block count:              131072", &format!("Block count:              {blocks}"))
            .replace("(Blocks 98304-131071)", &format!("(Blocks 98304-{})", blocks - 1));
        (text, blocks * 4096 - 32 * MIB)
    }

    #[test]
    fn a_cut_that_would_drop_the_last_group_or_leave_it_without_its_bookkeeping_is_not_made() {
        // What the last group keeps here: 2 bitmaps, 512 blocks of inodes, a
        // superblock's copy, 1 block of descriptors, 511 reserved, and 50.
        let (text, cut) = last_group_left(1077);
        assert_eq!(forced_fits(&text, cut), Ok(true));
        let (text, cut) = last_group_left(1076);
        assert_eq!(forced_fits(&text, cut), Ok(false), "one block under what it keeps");
        // A last group of 4000 blocks: the cut falls in the group before it.
        let (text, _) = last_group_left(0);
        let smaller = text.replace("Block count:              106496", "Block count:              102304").replace("(Blocks 98304-106495)", "(Blocks 98304-102303)");
        assert_eq!(forced_fits(&smaller, 102304 * 4096 - 32 * MIB), Ok(false));
    }

    #[test]
    fn a_filesystem_with_bigalloc_or_meta_bg_is_never_cut_this_way() {
        for feature in ["bigalloc", "meta_bg"] {
            let features = format!("{FLEX} {feature}");
            assert_eq!(forced_fits(&listing(&features, ["1000-30000", "", "", "98304-131071"]), TARGET), Ok(false), "{feature}");
        }
    }

    #[test]
    fn the_header_is_read_before_the_groups_and_its_free_count_is_no_run() {
        // "Group descriptor size:" opens like a group's line and the header's
        // "Free blocks:" holds a count: neither is taken for a group's.
        let text = listing(FLEX, ["1000-20000", "", "", ""]);
        let fs = Listing::read(&text).unwrap();
        assert_eq!((fs.blocks, fs.block_size, fs.inode_blocks, fs.reserved_gdt, fs.descriptor_size), (131072, 4096, 512, 511, 64));
        assert_eq!(fs.groups.len(), 4);
        assert_eq!(fs.groups[0].free, [(1000, 20000)]);
        assert!(fs.groups[1..].iter().all(|g| g.free.is_empty()));
        // Without a reserve or a descriptor size, ext4's defaults.
        let plain = listing(FLEX, ["", "", "", ""]).replace("Group descriptor size:    64\n", "").replace("Reserved GDT blocks:      511\n", "");
        let fs = Listing::read(&plain).unwrap();
        assert_eq!((fs.reserved_gdt, fs.descriptor_size), (0, 32));
    }

    #[test]
    fn a_groups_line_is_its_number_and_its_blocks_and_nothing_else() {
        assert_eq!(group_line("Group 31: (Blocks 1015808-1048575) csum 0xb56f [INODE_UNINIT, ITABLE_ZEROED]"), Some((1015808, 1048575)));
        assert_eq!(group_line("Group 0: (Blocks 1-8192)"), Some((1, 8192)), "a filesystem of 1 KiB blocks starts at block 1");
        for not in ["Group descriptor size:    64", "Group x: (Blocks 1-2)", "Group 1: (Blocks 9-8)", "Group 1: (Blocks 1-2", "  Group 1: (Blocks 1-2)", "Group -1: (Blocks 1-2)"] {
            assert_eq!(group_line(not), None, "{not:?}");
        }
    }

    #[test]
    fn a_listing_this_does_not_read_is_an_error() {
        let good = listing(FLEX, ["1000-20000", "", "", "98304-131071"]);
        for (what, bad) in [
            ("no groups", good.split("Group 0:").next().unwrap().to_string()),
            ("a block count past the last group", good.replace("Block count:              131072", "Block count:              131073")),
            ("a run outside its group", good.replace("Free blocks: 1000-20000", "Free blocks: 1000-40000")),
            ("a run that is no number", good.replace("Free blocks: 1000-20000", "Free blocks: 1000-twenty")),
            ("a block size ext4 does not have", good.replace("Block size:               4096", "Block size:               4095")),
            ("no features", good.replace("Filesystem features:", "Filesystem traits:")),
        ] {
            assert!(forced_fits(&bad, TARGET).is_err(), "{what}");
        }
        assert!(forced_fits(&good, 131072 * 4096).is_err(), "a target at the end cuts nothing");
    }

    #[test]
    fn any_part_of_a_listing_is_read_or_refused_and_never_panics() {
        let good = listing(FLEX, ["1000-20000, 20002", "32768-40000", "", "98304-131071"]);
        for end in 0..=good.len() {
            if good.is_char_boundary(end) {
                let _ = forced_fits(&good[..end], TARGET);
            }
        }
        let huge = "Filesystem features: flex_bg\nBlock count: 18446744073709551615\nBlock size: 65536\nInode blocks per group: 18446744073709551615\nReserved GDT blocks: 18446744073709551615\nGroup descriptor size: 18446744073709551615\nGroup 0: (Blocks 0-18446744073709551614)\n  Free blocks: 0-18446744073709551614\n";
        for garbage in ["", "Group 1: (Blocks 9-8)", "Group x: (Blocks 1-2)\n  Free blocks: 1-2", "Block size: 0\nBlock count: 0", "\u{0}\u{ffff}", huge] {
            let _ = forced_fits(garbage, TARGET);
            let _ = forced_fits(garbage, u64::MAX);
        }
    }
}
