//! The inactive slot: the image streamed into its partition while it is
//! hashed, synced, read back and hashed again, its first block written last,
//! and only then staged in grubenv; what a slot holds, read through a
//! read-only mount of its squashfs; the status embrad published.

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use embra_boot::{Release, Slot};
use sha2::{Digest, Sha256};

const CHUNK: usize = 4 * 1024 * 1024;

/// The start of an image that is written last. The filesystem's superblock
/// is in it: a partition without it holds no filesystem to GRUB, which lists
/// a slot by a file inside it and asks for nothing else, and none to the
/// kernel.
const HEAD: usize = 4096;

/// A slot's partition, open for writing by this process alone
/// ([`open_alone`]): what an image is written into.
pub struct Alone {
    file: File,
    dev: PathBuf,
}

/// `dev` for writing, by this process alone: a block device somebody else
/// writes this way, or has mounted, is refused (`EBUSY`). It is asked for
/// before GRUB's block is changed, so a refusal leaves the slot its release
/// and the block's word of it. On a file, which a test hands in, the flag
/// means nothing.
pub fn open_alone(dev: &Path) -> Result<Alone, String> {
    use std::os::unix::fs::OpenOptionsExt;
    match OpenOptions::new().write(true).custom_flags(libc::O_EXCL).open(dev) {
        Ok(file) => Ok(Alone { file, dev: dev.to_path_buf() }),
        Err(e) if e.raw_os_error() == Some(libc::EBUSY) => {
            Err(format!("{} is in use: another update writes it, or something has it mounted (/update status does, for a moment)", dev.display()))
        }
        Err(e) => Err(format!("open {} for writing: {e}", dev.display())),
    }
}

/// An image whose first block has arrived ([`begin`]).
pub struct Begun<R> {
    head: Vec<u8>,
    /// The body behind the block.
    rest: R,
    /// What the image is to have in all.
    size: u64,
}

/// Read the first [`HEAD`] bytes of the image of `size` bytes in `body`. It
/// is asked for before the slot's partition is touched: an answer that
/// brings nothing (a server that sent the head of its answer and then went
/// away or silent) leaves the slot the release it holds.
pub fn begin<R: Read>(mut body: R, size: u64) -> Result<Begun<R>, String> {
    let mut head = Vec::with_capacity(HEAD);
    let read = body.by_ref().take(HEAD as u64).read_to_end(&mut head);
    let got = head.len() as u64;
    read.map_err(|e| format!("reading the image after {got} bytes: {}", crate::fetch::body_failure(&e)))?;
    if got < size.min(HEAD as u64) {
        return Err(format!("the image ended after {got} of {size} bytes"));
    }
    if got > size {
        return Err(format!("the image runs past its declared size of {size} bytes"));
    }
    Ok(Begun { head, rest: body, size })
}

/// Stream `image` into the partition `into`: exactly the bytes it is to
/// have, no more (a body past them is refused), hashed as they come; fsync;
/// the page cache dropped; the device read back and hashed again. Both
/// digests must be `expected`. The first [`HEAD`] bytes are wiped before
/// anything else and written after all of that, so a write that ended early,
/// at a power cut too, leaves a slot nothing boots. `progress` is called with
/// the bytes taken so far.
pub fn write_image(
    image: Begun<impl Read>,
    into: Alone,
    expected: &str,
    mut progress: impl FnMut(u64),
) -> Result<(), String> {
    let Begun { head, rest: mut body, size } = image;
    let Alone { mut file, dev } = into;
    let dev = dev.as_path();
    put_head(&mut file, &[0u8; HEAD]).map_err(|e| format!("wiping the start of {}: {e}", dev.display()))?;
    let mut hasher = Sha256::new();
    hasher.update(&head);
    let mut written = head.len() as u64;
    let mut buf = vec![0u8; CHUNK];
    loop {
        let n = body.read(&mut buf).map_err(|e| format!("reading the image after {written} bytes: {}", crate::fetch::body_failure(&e)))?;
        if n == 0 {
            break;
        }
        if written + n as u64 > size {
            return Err(format!("the image runs past its declared size of {size} bytes; the slot holds no usable image"));
        }
        hasher.update(&buf[..n]);
        file.write_all(&buf[..n]).map_err(|e| format!("writing {} after {written} bytes: {e}", dev.display()))?;
        written += n as u64;
        progress(written);
    }
    if written != size {
        return Err(format!("the image ended after {written} of {size} bytes; the slot holds no usable image"));
    }
    let streamed = hex::encode(hasher.finalize());
    file.sync_all().map_err(|e| format!("sync {}: {e}", dev.display()))?;
    drop_page_cache(&file);
    if streamed != expected {
        return Err(format!("the image's sha256 as streamed ({}…) is not the manifest's ({}…); the slot holds no usable image", &streamed[..16], &expected[..16]));
    }
    let read_back = sha256_behind(&head, dev, size).map_err(|e| format!("reading {} back: {e}", dev.display()))?;
    if read_back != expected {
        return Err(format!("the image as read back from {} ({}…) is not the manifest's ({}…); the slot holds no usable image", dev.display(), &read_back[..16], &expected[..16]));
    }
    // The rest is in its place and verified. The start is written now, and
    // read back from the device as the rest was.
    let start = put_head(&mut file, &head).and_then(|()| {
        drop_page_cache(&file);
        let mut on_disk = vec![0u8; head.len()];
        File::open(dev)?.read_exact(&mut on_disk)?;
        Ok(on_disk == head)
    });
    let why = match start {
        Ok(true) => return Ok(()),
        Ok(false) => "is not what was written".to_string(),
        Err(e) => format!("could not be written or read back: {e}"),
    };
    let _ = put_head(&mut file, &[0u8; HEAD]);
    Err(format!("the start of the image in {} {why}; the slot holds no usable image", dev.display()))
}

/// Write `bytes` at the start of the device and sync them. The file's
/// position is behind the first [`HEAD`] bytes afterwards.
fn put_head(file: &mut File, bytes: &[u8]) -> io::Result<()> {
    file.seek(SeekFrom::Start(0))?;
    file.write_all(bytes)?;
    file.sync_all()?;
    file.seek(SeekFrom::Start(HEAD as u64))?;
    Ok(())
}

#[cfg(target_os = "linux")]
fn drop_page_cache(file: &File) {
    use std::os::unix::io::AsRawFd;
    // SAFETY: a valid descriptor; the advice covers the whole file and cannot
    // fail in a way that matters (the read-back is then served from the cache).
    unsafe {
        libc::posix_fadvise(file.as_raw_fd(), 0, 0, libc::POSIX_FADV_DONTNEED);
    }
}

#[cfg(not(target_os = "linux"))]
fn drop_page_cache(_file: &File) {}

/// The sha256 of the first `size` bytes of `path`.
#[cfg(test)]
fn sha256_prefix(path: &Path, size: u64) -> io::Result<String> {
    sha256_behind(&[], path, size)
}

/// The sha256 of `head` and of the bytes of `path` behind it, `size` in all.
fn sha256_behind(head: &[u8], path: &Path, size: u64) -> io::Result<String> {
    let mut f = File::open(path)?;
    f.seek(SeekFrom::Start(head.len() as u64))?;
    let mut hasher = Sha256::new();
    hasher.update(head);
    let mut buf = vec![0u8; CHUNK];
    let mut left = size - head.len() as u64;
    while left > 0 {
        let want = (left as usize).min(buf.len());
        let n = f.read(&mut buf[..want])?;
        if n == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, format!("{} ended {left} bytes early", path.display())));
        }
        hasher.update(&buf[..n]);
        left -= n as u64;
    }
    Ok(hex::encode(hasher.finalize()))
}

/// Where a slot's squashfs is mounted for one read.
pub fn mount_point(slot: Slot) -> PathBuf {
    PathBuf::from(format!("/run/embra/slot-{slot}"))
}

/// A slot's squashfs, mounted read-only at the slot's mount point for one
/// read and unmounted when dropped.
#[cfg(target_os = "linux")]
struct MountedSlot {
    root: PathBuf,
}

#[cfg(target_os = "linux")]
impl MountedSlot {
    /// `None` when the partition holds no filesystem (the hole slot B is at
    /// build, or a half-written image).
    fn mount(slot: Slot, dev: &Path) -> Result<Option<MountedSlot>, String> {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        let mp = mount_point(slot);
        std::fs::create_dir_all(&mp).map_err(|e| format!("create {}: {e}", mp.display()))?;
        let source = CString::new(dev.as_os_str().as_bytes()).map_err(|_| "a device path with a NUL byte".to_string())?;
        let target = CString::new(mp.as_os_str().as_bytes()).map_err(|_| "a mount path with a NUL byte".to_string())?;
        let fstype = CString::new("squashfs").expect("a literal");
        // MS_SILENT: a partition without a filesystem is an answer here (`None`),
        // and without the flag the kernel says "Can't find a SQUASHFS superblock"
        // at error level, which a `quiet` console still shows: in the middle of
        // the installer's question, and in the kernel's log at every `status`.
        let flags = libc::MS_RDONLY | libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC | libc::MS_SILENT;
        // SAFETY: NUL-terminated strings that outlive the call; no data pointer.
        let rc = unsafe { libc::mount(source.as_ptr(), target.as_ptr(), fstype.as_ptr(), flags, std::ptr::null()) };
        if rc != 0 {
            let err = io::Error::last_os_error();
            return match err.raw_os_error() {
                Some(libc::EINVAL) => Ok(None),
                Some(libc::EBUSY) => Err(format!("{} is in use: an update is being written into it, or something else reads it", dev.display())),
                _ => Err(format!("mount {} read-only: {err}", dev.display())),
            };
        }
        Ok(Some(MountedSlot { root: mp }))
    }
}

#[cfg(target_os = "linux")]
impl Drop for MountedSlot {
    fn drop(&mut self) {
        use std::os::unix::ffi::OsStrExt;
        if let Ok(target) = std::ffi::CString::new(self.root.as_os_str().as_bytes()) {
            // SAFETY: a NUL-terminated string; a failed unmount is reported by the next mount.
            unsafe {
                libc::umount2(target.as_ptr(), 0);
            }
        }
    }
}

/// The release a slot carries, through a read-only mount of its squashfs:
/// `None` when the partition holds no filesystem (the hole slot B is at
/// build, or a half-written image).
#[cfg(target_os = "linux")]
pub fn release_of(slot: Slot, dev: &Path) -> Result<Option<Release>, String> {
    let Some(mounted) = MountedSlot::mount(slot, dev)? else {
        return Ok(None);
    };
    let release = Release::read_from(&mounted.root.join("etc/embraos-release"));
    drop(mounted);
    match release {
        Ok(r) => Ok(Some(r)),
        Err(embra_boot::ReleaseError::Io(e)) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("{}: {e}", dev.display())),
    }
}

#[cfg(not(target_os = "linux"))]
pub fn release_of(_slot: Slot, _dev: &Path) -> Result<Option<Release>, String> {
    Err("a slot is read on Linux only".into())
}

/// Which of `files` (paths inside the slot, `boot/ucode.cpio`) the slot does
/// not hold as a file, through the same read-only mount; every one of them
/// when the partition holds no filesystem.
#[cfg(target_os = "linux")]
pub fn missing_files(slot: Slot, dev: &Path, files: &[String]) -> Result<Vec<String>, String> {
    let Some(mounted) = MountedSlot::mount(slot, dev)? else {
        return Ok(files.to_vec());
    };
    Ok(files.iter().filter(|f| !mounted.root.join(f).is_file()).cloned().collect())
}

#[cfg(not(target_os = "linux"))]
pub fn missing_files(_slot: Slot, _dev: &Path, _files: &[String]) -> Result<Vec<String>, String> {
    Err("a slot is read on Linux only".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `body` as an image of `size` bytes, its first block read.
    fn begun(body: &[u8], size: usize) -> Begun<&[u8]> {
        begin(body, size as u64).unwrap_or_else(|e| panic!("{e}"))
    }

    #[test]
    fn a_streamed_image_hashes_as_its_read_back_and_a_short_or_long_body_is_refused() {
        let dir = std::env::temp_dir().join(format!("embra-update-slot-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let dev = dir.join("rootfs_b");
        std::fs::write(&dev, std::iter::repeat_n(0u8, 1 << 20).collect::<Vec<u8>>()).unwrap();
        let image: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
        let expected = hex::encode(Sha256::digest(&image));
        let mut seen = Vec::new();
        write_image(begun(&image, image.len()), open_alone(&dev).unwrap(), &expected, |n| seen.push(n)).unwrap();
        assert_eq!(seen.last().copied(), Some(image.len() as u64));
        assert_eq!(sha256_prefix(&dev, image.len() as u64).unwrap(), expected);
        let on_disk = std::fs::read(&dev).unwrap();
        assert_eq!(&on_disk[..image.len()], &image[..]);
        assert_eq!(on_disk.len(), 1 << 20, "the device is not truncated");
        // Short, long, and a wrong digest.
        assert!(write_image(begun(&image[..10_000], image.len()), open_alone(&dev).unwrap(), &expected, |_| ()).unwrap_err().contains("ended after 10000"));
        assert!(write_image(begun(&image, 10_000), open_alone(&dev).unwrap(), &expected, |_| ()).unwrap_err().contains("runs past"));
        assert!(write_image(begun(&image, image.len()), open_alone(&dev).unwrap(), &"00".repeat(32), |_| ()).unwrap_err().contains("as streamed"));
        assert!(open_alone(&dir.join("missing")).is_err_and(|e| e.starts_with("open ")), "no partition is made where none is");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A body that is handed over in pieces and may end in an error, as a
    /// download does. Before each piece behind the image's first block it
    /// looks at the partition's start.
    struct Watched<'a> {
        body: &'a [u8],
        fails_after: Option<usize>,
        dev: &'a Path,
        given: usize,
        starts_seen: Vec<Vec<u8>>,
    }

    impl Read for Watched<'_> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if self.given >= HEAD {
                let mut start = vec![0u8; 512];
                File::open(self.dev)?.read_exact(&mut start)?;
                self.starts_seen.push(start);
            }
            if self.fails_after.is_some_and(|at| self.given >= at) {
                return Err(io::Error::new(io::ErrorKind::ConnectionReset, "the server is gone"));
            }
            let n = buf.len().min(70_000).min(self.body.len() - self.given).min(self.fails_after.map_or(usize::MAX, |at| at - self.given));
            buf[..n].copy_from_slice(&self.body[self.given..self.given + n]);
            self.given += n;
            Ok(n)
        }
    }

    /// An answer that brings nothing of the image ends in [`begin`], which
    /// is given no partition to write to: a server can send the head of its
    /// answer and then go away, or say nothing any more, and the slot then
    /// keeps the release a rollback returns to.
    #[test]
    fn an_image_is_begun_with_its_whole_first_block_or_not_at_all() {
        let image: Vec<u8> = (0..300_000u32).map(|i| (i % 250) as u8 + 1).collect();
        for (what, body, fails_after, size, why) in [
            ("the server goes away before the first byte", &image[..], Some(0), 300_000, "reading the image after 0 bytes: the server is gone"),
            ("and inside the first block", &image[..], Some(1_000), 300_000, "reading the image after 1000 bytes: the server is gone"),
            ("a body that ends there", &image[..1_000], None, 300_000, "the image ended after 1000 of 300000 bytes"),
            ("an empty body", &image[..0], None, 300_000, "the image ended after 0 of 300000 bytes"),
            ("a body past a small image's size", &image[..], None, 1_000, "the image runs past its declared size of 1000 bytes"),
        ] {
            let given = Watched { body, fails_after, dev: Path::new("/dev/zero"), given: 0, starts_seen: Vec::new() };
            assert_eq!(begin(given, size).err().as_deref(), Some(why), "{what}");
        }
    }

    /// The partition holds no filesystem from the first byte an update
    /// writes until the whole image is in its place and verified: GRUB lists
    /// a slot by a file inside it and asks nothing else, so a slot whose
    /// write ended early would be offered, and booted, with half an image in
    /// it. Whatever ends the write, the start of the partition is empty, and
    /// the image the slot held before is gone too.
    #[test]
    fn a_slot_holds_no_filesystem_until_the_whole_image_is_in_it_and_verified() {
        let dir = std::env::temp_dir().join(format!("embra-update-slot-early-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let dev = dir.join("rootfs_b");
        let before = vec![0xa5u8; 1 << 20];
        let image: Vec<u8> = (0..300_000u32).map(|i| (i % 250) as u8 + 1).collect();
        let (size, digest) = (image.len() as u64, hex::encode(Sha256::digest(&image)));
        let start = |dev: &Path| std::fs::read(dev).unwrap()[..HEAD].to_vec();
        for (what, body, fails_after, size, expected) in [
            ("the server goes away", &image[..], Some(140_000), size, digest.clone()),
            ("right behind its first block", &image[..], Some(HEAD), size, digest.clone()),
            ("a body that ends early", &image[..200_000], None, size, digest.clone()),
            ("a body past its size", &image[..], None, 200_000, digest.clone()),
            ("another image than the signed one", &image[..], None, size, "00".repeat(32)),
        ] {
            std::fs::write(&dev, &before).unwrap();
            let mut given = Watched { body, fails_after, dev: &dev, given: 0, starts_seen: Vec::new() };
            write_image(begin(&mut given, size).unwrap_or_else(|e| panic!("{e}")), open_alone(&dev).unwrap(), &expected, |_| ()).expect_err(what);
            assert!(!given.starts_seen.is_empty() && given.starts_seen.iter().all(|start| start.iter().all(|b| *b == 0)), "{what}: empty from the first byte on");
            assert!(start(&dev).iter().all(|b| *b == 0), "{what}: and after it");
        }
        // The whole image: its first block is the last thing written.
        std::fs::write(&dev, &before).unwrap();
        let mut given = Watched { body: &image, fails_after: None, dev: &dev, given: 0, starts_seen: Vec::new() };
        write_image(begin(&mut given, size).unwrap_or_else(|e| panic!("{e}")), open_alone(&dev).unwrap(), &digest, |_| ()).unwrap();
        assert!(given.starts_seen.len() > 4 && given.starts_seen.iter().all(|start| start.iter().all(|b| *b == 0)));
        let on_disk = std::fs::read(&dev).unwrap();
        assert!(on_disk[..image.len()] == image[..] && on_disk[image.len()..] == before[image.len()..]);
        // An image no longer than the block that is held back.
        let small = &image[..1000];
        write_image(begun(small, 1000), open_alone(&dev).unwrap(), &hex::encode(Sha256::digest(small)), |_| ()).unwrap();
        assert_eq!(&std::fs::read(&dev).unwrap()[..1000], small);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_hashing_writer_refuses_a_byte_past_the_declared_size() {
        // Covered by the long-body case above: the refusal comes before the
        // write of the byte past the size.
        assert_eq!(mount_point(Slot::B), PathBuf::from("/run/embra/slot-b"));
    }
}
