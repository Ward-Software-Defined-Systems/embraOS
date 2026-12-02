//! embra-init — Initramfs early boot for embraOS.
//!
//! This is a minimal, synchronous Rust binary. No tokio, no async.
//! It must work before the full OS is available.
//!
//! Every line it prints goes to both boot consoles — the serial line, which
//! `/dev/console` is, and the display (`embra_boot::console::BootConsole`):
//! a VM with a display and no serial port sees why a boot stopped.

#[cfg(target_os = "linux")]
use embra_boot::console::BootConsole;

/// One line on both consoles, prefixed like every embra-init line.
#[cfg(target_os = "linux")]
macro_rules! say {
    ($console:expr, $($arg:tt)*) => {
        $console.line(&format!("[embra-init] {}", format_args!($($arg)*)))
    };
}

fn main() {
    #[cfg(target_os = "linux")]
    {
        // The pseudo-filesystems come first and silently: /dev/tty0 exists
        // once devtmpfs is mounted, and the console opens after that.
        let mut console = match early_mounts() {
            Ok(()) => BootConsole::open(),
            Err(e) => fatal(&mut BootConsole::open(), &e),
        };
        say!(console, "embraOS early boot starting");
        say!(console, "Mounted /proc, /sys and /dev");
        if let Err(e) = boot(&mut console) {
            fatal(&mut console, &e);
        }
    }

    #[cfg(not(target_os = "linux"))]
    {
        eprintln!("[embra-init] Not running on Linux — this binary is for initramfs only");
        eprintln!("[embra-init] Boot sequence would be:");
        eprintln!("[embra-init]   1. Mount /proc, /sys, /dev");
        eprintln!("[embra-init]   2. Mount the SquashFS rootfs of the slot the kernel line names (embra.slot=a|b,");
        eprintln!("[embra-init]      partition rootfs_a|rootfs_b by GPT name, on the disk that holds the partition the boot menu");
        eprintln!("[embra-init]      was read from, embra.esp=<identifier>; without it the first disk that carries the name, the");
        eprintln!("[embra-init]      Phase 1 name rootfs, then /dev/vda2) → /mnt/root");
        eprintln!("[embra-init]   3. Mount STATE (GPT name state on that disk, then /dev/vda3) → /mnt/root/embra/state");
        eprintln!("[embra-init]   4. Mount DATA (GPT name data on that disk, then /dev/vda4) → /mnt/root/embra/data");
        eprintln!("[embra-init]   5. Mount ephemeral tmpfs → /mnt/root/embra/ephemeral");
        eprintln!("[embra-init]   6. Switch root to /mnt/root (move the mount, chroot; pivot_root fails from an initramfs)");
        eprintln!("[embra-init]   7. exec /sbin/embrad");
        eprintln!("[embra-init] With embra.mode=install: the installation medium is found by its manifest, the rootfs it");
        eprintln!("[embra-init]   carries is the root (a loop device), STATE and DATA are tmpfs, the medium stays at /run/embra/media");
        std::process::exit(1);
    }
}

/// The reason on both consoles, then the halt: an initramfs that cannot
/// mount its root has nothing to wait for, and a halt is what the operator
/// sees in QEMU, where a sleep forever looked like a hang (#29).
#[cfg(target_os = "linux")]
fn fatal(console: &mut BootConsole, e: &dyn std::fmt::Display) -> ! {
    say!(console, "FATAL: {e}");
    say!(console, "Halting: the boot cannot continue");
    std::thread::sleep(std::time::Duration::from_secs(2));
    let _ = nix::sys::reboot::reboot(nix::sys::reboot::RebootMode::RB_HALT_SYSTEM);
    // reboot(2) returned: stay here rather than exit, which would
    // panic the kernel ("Attempted to kill init!").
    loop {
        std::thread::sleep(std::time::Duration::from_secs(3600));
    }
}

/// Step 1: the essential pseudo-filesystems. Before the console: the error
/// names the mount that failed.
#[cfg(target_os = "linux")]
fn early_mounts() -> Result<(), String> {
    use nix::mount::{mount, MsFlags};
    for (source, target, fstype) in [("proc", "/proc", "proc"), ("sysfs", "/sys", "sysfs"), ("devtmpfs", "/dev", "devtmpfs")] {
        std::fs::create_dir_all(target).map_err(|e| format!("mkdir {target}: {e}"))?;
        mount(Some(source), target, Some(fstype), MsFlags::empty(), None::<&str>).map_err(|e| format!("mount {target}: {e}"))?;
    }
    Ok(())
}

/// Where the root to be is assembled before the switch.
#[cfg(target_os = "linux")]
const NEWROOT: &str = "/mnt/root";

/// STATE and DATA hold files, never programs: `nosuid,nodev,noexec` (#6,
/// #29). The Guardian's build writes under DATA and executes nothing there
/// (rustc and rust-lld run from the rootfs), wasmtime runs a tool from
/// memory, and git runs no hook (the hooks path is pinned to an empty
/// directory under STATE).
#[cfg(target_os = "linux")]
const DATA_FLAGS: nix::mount::MsFlags = nix::mount::MsFlags::MS_NOSUID.union(nix::mount::MsFlags::MS_NODEV).union(nix::mount::MsFlags::MS_NOEXEC);

#[cfg(target_os = "linux")]
fn boot(console: &mut BootConsole) -> Result<(), Box<dyn std::error::Error>> {
    use embra_boot::{BootMode, Cmdline, Slot, slot};
    use nix::mount::{mount, MsFlags};

    let cmdline = Cmdline::read();
    // The installer's boot: the rootfs the medium carries, STATE and DATA
    // on tmpfs, the medium kept for the installer. An unknown mode value is
    // embrad's to report; a disk boot goes on below.
    if cmdline.mode().ok() == Some(BootMode::Install) {
        return install_boot(console, &cmdline);
    }

    // Step 2: Find and mount the SquashFS rootfs. Partitions are found by
    // their GPT names (embra-boot reads the kernel's uevents, no udev): the
    // slot GRUB booted is on the kernel line as embra.slot=a|b, and its
    // partition is rootfs_a or rootfs_b. A line without it (the direct-kernel
    // path of run-qemu.sh, a Phase 1 disk) tries slot A and then the Phase 1
    // name `rootfs`; /dev/vda2 is the last resort. A kernel from one slot
    // never gets the rootfs of another: an invalid slot value is fatal.
    //
    // Nor does a kernel from one disk get the rootfs, STATE or DATA of
    // another. Every installed disk carries the same names, and GRUB reads
    // the kernel from its own disk; the menu names the partition it was read
    // from (embra.esp=<identifier>), and the three partitions are taken from
    // the disk that holds it. A line that names none leaves the names over
    // every disk, the first that carries one, as it was before the menu
    // said: a second such disk is then said on both consoles.
    let booted = cmdline.slot()?;
    let rootfs_names: Vec<&str> = match booted {
        Some(s) => vec![s.partition_name()],
        None => vec![Slot::A.partition_name(), slot::LEGACY_ROOTFS_PARTITION],
    };
    match booted {
        Some(s) => say!(console, "Waiting for block devices (slot {s})..."),
        None => say!(console, "Waiting for block devices (no slot on the kernel line)..."),
    }
    let disk = boot_disk(console, &cmdline);
    let disk = disk.as_deref();
    let rootfs_dev = resolve_partition(console, disk, &rootfs_names, "/dev/vda2")?;
    if disk.is_none() {
        say_of_other_disks(console, &rootfs_names);
    }

    std::fs::create_dir_all(NEWROOT)?;

    // Read-only, and it stays so: the root filesystem is immutable. What
    // is written at run time lives on STATE, DATA or tmpfs.
    say!(console, "Mounting SquashFS rootfs from {}", rootfs_dev.display());
    mount(
        Some(rootfs_dev.as_path()),
        NEWROOT,
        Some("squashfs"),
        MsFlags::MS_RDONLY,
        None::<&str>,
    )?;

    // Step 3: Mount STATE partition
    let state_path = format!("{}/embra/state", NEWROOT);
    std::fs::create_dir_all(&state_path)?;
    let data_flags = DATA_FLAGS;

    let state_dev = resolve_partition(console, disk, &[slot::STATE_PARTITION], "/dev/vda3")?;
    say!(console, "Mounting STATE partition from {} (nosuid,nodev,noexec)", state_dev.display());
    mount(
        Some(state_dev.as_path()),
        state_path.as_str(),
        Some("ext4"),
        data_flags,
        None::<&str>,
    )?;

    // Step 4: Mount DATA partition
    let data_path = format!("{}/embra/data", NEWROOT);
    std::fs::create_dir_all(&data_path)?;

    let data_dev = resolve_partition(console, disk, &[slot::DATA_PARTITION], "/dev/vda4")?;
    say!(console, "Mounting DATA partition from {} (nosuid,nodev,noexec)", data_dev.display());
    mount(
        Some(data_dev.as_path()),
        data_path.as_str(),
        Some("ext4"),
        data_flags,
        None::<&str>,
    )?;

    switch_and_exec(console)
}

/// The installer's boot (`embra.mode=install`): the installation medium is
/// found by trying every block device as ISO 9660 until one carries
/// /embraos/install.manifest (a USB stick enumerates seconds after the
/// kernel starts, so up to 30 s; `embra.media=<device>` names one), the
/// rootfs squashfs it carries is attached to a loop device and mounted as
/// the root, STATE and DATA are tmpfs (nothing of this boot persists), and
/// the medium moves under the new root at /run/embra/media, where embrad's
/// install mode hands it to the installer.
#[cfg(target_os = "linux")]
fn install_boot(console: &mut BootConsole, cmdline: &embra_boot::Cmdline) -> Result<(), Box<dyn std::error::Error>> {
    use embra_boot::{loopdev, media, partitions};
    use nix::mount::{mount, MsFlags};
    use std::path::Path;
    use std::time::Duration;

    const MEDIA: &str = "/media";
    const WAIT: Duration = Duration::from_secs(30);

    match cmdline.media() {
        Some(dev) => say!(console, "Installer boot: looking for the installation medium on {dev}..."),
        None => say!(console, "Installer boot: looking for the installation medium (every block device, up to {} s)...", WAIT.as_secs()),
    }
    let found = {
        let mut say_line = |l: &str| say!(console, "{l}");
        media::probe(Path::new(partitions::SYS_CLASS_BLOCK), Path::new(partitions::DEV), Path::new(MEDIA), WAIT, cmdline.media(), &mut say_line)
    }
    .ok_or_else(|| format!("no installation medium: no block device carries /{} within {} s", media::MANIFEST_RELATIVE, WAIT.as_secs()))?;
    let m = &found.manifest;
    say!(console, "Installation medium: {} (embraOS {} {}, {} {})", found.device.display(), m.version, m.build_id, m.arch, m.engine);

    // The medium's rootfs, on a loop device, as the root.
    let squash = Path::new(MEDIA).join(&m.rootfs);
    let loop_dev = loopdev::attach_read_only(&squash).map_err(|e| format!("loop device over {}: {e}", squash.display()))?;
    std::fs::create_dir_all(NEWROOT)?;
    say!(console, "Mounting the medium's rootfs ({}) from {}", m.rootfs, loop_dev.display());
    mount(Some(loop_dev.as_path()), NEWROOT, Some("squashfs"), MsFlags::MS_RDONLY, None::<&str>)?;

    // STATE and DATA: tmpfs, the flags of a disk boot.
    for (sub, size) in [("state", "size=64M"), ("data", "size=256M")] {
        let path = format!("{NEWROOT}/embra/{sub}");
        std::fs::create_dir_all(&path)?;
        mount(Some("tmpfs"), path.as_str(), Some("tmpfs"), DATA_FLAGS, Some(size))?;
    }
    say!(console, "STATE and DATA are tmpfs for this boot: nothing of it persists");

    // The medium moves under the new root; embrad's own /run mount is
    // skipped when /run is mounted already, so it survives.
    let run = format!("{NEWROOT}/run");
    std::fs::create_dir_all(&run)?;
    mount(Some("tmpfs"), run.as_str(), Some("tmpfs"), MsFlags::MS_NOSUID | MsFlags::MS_NODEV, None::<&str>)?;
    let media_in_root = format!("{NEWROOT}/run/embra/media");
    std::fs::create_dir_all(&media_in_root)?;
    mount(Some(MEDIA), media_in_root.as_str(), None::<&str>, MsFlags::MS_MOVE, None::<&str>)?;
    say!(console, "The medium stays mounted at /run/embra/media for the installer");

    switch_and_exec(console)
}

/// The tail every boot shares: the ephemeral tmpfs, the pseudo-filesystems
/// moved into the new root, the switch, embrad.
#[cfg(target_os = "linux")]
fn switch_and_exec(console: &mut BootConsole) -> Result<(), Box<dyn std::error::Error>> {
    use nix::mount::{mount, MsFlags};
    use nix::unistd::{chdir, execve};
    use std::ffi::CString;

    // Step 5: Mount EPHEMERAL (tmpfs). size= is a CAP, not a reservation —
    // pages allocate only on write. 512M (was 256M, 2026-07-31) gives the
    // service logs headroom for their self-diagnostics role (system_logs)
    // on months-long uptimes, while staying at 12.5% of the 4G reference
    // VM; the one realistic fill scenario is a long-lived debug log spec.
    let eph_path = format!("{}/embra/ephemeral", NEWROOT);
    std::fs::create_dir_all(&eph_path)?;
    mount(
        Some("tmpfs"),
        eph_path.as_str(),
        Some("tmpfs"),
        MsFlags::MS_NOSUID | MsFlags::MS_NODEV | MsFlags::MS_NOEXEC,
        Some("size=512M"),
    )?;

    // Step 6: Move mount points into new root
    let new_proc = format!("{}/proc", NEWROOT);
    let new_sys = format!("{}/sys", NEWROOT);
    let new_dev = format!("{}/dev", NEWROOT);
    std::fs::create_dir_all(&new_proc)?;
    std::fs::create_dir_all(&new_sys)?;
    std::fs::create_dir_all(&new_dev)?;

    mount(Some("/proc"), new_proc.as_str(), None::<&str>, MsFlags::MS_MOVE, None::<&str>)?;
    mount(Some("/sys"), new_sys.as_str(), None::<&str>, MsFlags::MS_MOVE, None::<&str>)?;
    mount(Some("/dev"), new_dev.as_str(), None::<&str>, MsFlags::MS_MOVE, None::<&str>)?;

    // Step 6.5: the initramfs is freed. Its files live in RAM for the life
    // of the boot unless somebody removes them (the classic switch_root
    // does), and with the firmware and microcode initrds GRUB loads beside
    // it (/lib/firmware, /kernel/x86/microcode) that is tens of MiB. Every
    // entry of the old root goes but the new root's mount point under
    // /mnt; the moved mount points are empty directories by now, and this
    // binary keeps running from memory after its file is gone.
    match free_initramfs(std::path::Path::new("/"), std::path::Path::new(NEWROOT)) {
        Ok(bytes) => say!(console, "Freed the initramfs: {} MiB back to the system", bytes / (1024 * 1024)),
        Err(e) => say!(console, "The initramfs was not freed ({e}); the boot continues"),
    }

    // Step 7: Switch root
    // pivot_root fails with EINVAL from initramfs (rootfs). The standard
    // approach is to chdir to the new root, mount --move it to /, chroot,
    // then exec init. This is what busybox switch_root does.
    say!(console, "Switching root to {}", NEWROOT);
    chdir(NEWROOT)?;
    mount(Some("."), "/", None::<&str>, MsFlags::MS_MOVE, None::<&str>)?;
    nix::unistd::chroot(".")?;
    chdir("/")?;

    // Step 8: exec embrad, with the kernel's environment cut to the
    // variables PID 1 keeps (embrad_environment): embrad's loader reads the
    // environment before embrad's own code runs.
    let (env, left) = embrad_environment(std::env::vars_os());
    if !left.is_empty() {
        say!(console, "The boot line's other variables stay behind: {}", left.join(", "));
    }
    say!(console, "Executing /sbin/embrad");
    let embrad = CString::new("/sbin/embrad")?;
    let args = [embrad.clone()];
    execve(&embrad, &args, &env)?;

    // execve doesn't return on success
    Err("execve returned unexpectedly".into())
}

/// The environment embrad is started with: the variables PID 1 keeps
/// (`embra_boot::cmdline::kept_environment`), each as `KEY=value`, and the
/// names of the rest for the console (never their values).
#[cfg(target_os = "linux")]
fn embrad_environment<I: IntoIterator<Item = (std::ffi::OsString, std::ffi::OsString)>>(vars: I) -> (Vec<std::ffi::CString>, Vec<String>) {
    use std::os::unix::ffi::OsStrExt;
    let (kept, dropped) = embra_boot::cmdline::kept_environment(vars);
    let env = kept
        .iter()
        .filter_map(|(name, value)| {
            let mut entry = name.as_bytes().to_vec();
            entry.push(b'=');
            entry.extend_from_slice(value.as_bytes());
            std::ffi::CString::new(entry).ok()
        })
        .collect();
    (env, dropped.iter().map(|n| n.to_string_lossy().into_owned()).collect())
}

/// Remove everything of the initramfs under `root` except the new root's
/// mount point (`newroot`, a path under `root`): files, links and the empty
/// directories the moved mounts left. Returns the bytes of regular files
/// removed. A directory that is a mount point is never entered: the only
/// one left by now is `newroot` itself.
fn free_initramfs(root: &std::path::Path, newroot: &std::path::Path) -> std::io::Result<u64> {
    let keep: Vec<std::path::PathBuf> = newroot.ancestors().map(std::path::Path::to_path_buf).collect();
    let mut freed = 0u64;
    fn walk(dir: &std::path::Path, keep: &[std::path::PathBuf], newroot: &std::path::Path, freed: &mut u64) -> std::io::Result<()> {
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            let path = entry.path();
            if path == newroot {
                continue;
            }
            let meta = std::fs::symlink_metadata(&path)?;
            if meta.is_dir() {
                if keep.contains(&path) {
                    // An ancestor of the new root: descend, remove the rest.
                    walk(&path, keep, newroot, freed)?;
                } else {
                    remove_tree(&path, freed)?;
                }
            } else {
                *freed += meta.len();
                std::fs::remove_file(&path)?;
            }
        }
        Ok(())
    }
    fn remove_tree(dir: &std::path::Path, freed: &mut u64) -> std::io::Result<()> {
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            let path = entry.path();
            let meta = std::fs::symlink_metadata(&path)?;
            if meta.is_dir() {
                remove_tree(&path, freed)?;
            } else {
                *freed += meta.len();
                std::fs::remove_file(&path)?;
            }
        }
        std::fs::remove_dir(dir)
    }
    walk(root, &keep, newroot, &mut freed)?;
    Ok(freed)
}


/// The disk this boot takes its slot, STATE and DATA from: the one that
/// holds the partition the boot menu was read from (`embra.esp=`, which the
/// menu of an installed disk puts on the kernel line). `None` when the line
/// names none (a menu from before it said, the direct-kernel path, a Phase 1
/// disk) or a partition that no disk here holds: the partitions are then
/// taken by name over every disk.
#[cfg(target_os = "linux")]
fn boot_disk(console: &mut BootConsole, cmdline: &embra_boot::Cmdline) -> Option<String> {
    use embra_boot::partitions::{self, BootDisk};
    // A disk on USB appears seconds after the kernel starts: the wait is the
    // one the installer gives its medium. A disk that is there costs none.
    const WAIT: std::time::Duration = std::time::Duration::from_secs(30);
    let named = cmdline.boot_partition()?;
    match partitions::wait_for_boot_disk(named, WAIT) {
        BootDisk::Named(disk) => {
            say!(console, "The boot menu was read from disk {disk}: this boot's partitions are that disk's");
            Some(disk)
        }
        BootDisk::NamedOnSeveral { taken, disks } => {
            say!(
                console,
                "WARNING: {} disks hold the partition the boot menu was read from ({}): one is a copy of another. Taking {taken}, the first",
                disks.len(),
                disks.join(", ")
            );
            Some(taken)
        }
        BootDisk::NotFound => {
            say!(
                console,
                "WARNING: no disk here holds the partition the boot menu was read from ({named}) after {} s; the partitions are taken by name, from the first disk that carries each",
                WAIT.as_secs()
            );
            None
        }
    }
}

/// Said once on both consoles when the partitions were taken by name and
/// more than one disk carries the slot's: the first was taken, and it may
/// not be the disk that was started.
#[cfg(target_os = "linux")]
fn say_of_other_disks(console: &mut BootConsole, rootfs_names: &[&str]) {
    let Some(disks) = rootfs_names.iter().map(|name| embra_boot::partitions::disks_with(name)).find(|disks| !disks.is_empty()) else {
        return;
    };
    if let Some(warning) = embra_boot::partitions::several_disks_warning(&disks) {
        say!(console, "WARNING: {warning}");
    }
}

/// The partition of the first of `names` that appears within five seconds:
/// on `disk` and on no other when the boot's disk is known, where a missing
/// one is an error. Without a disk, over every disk, else `legacy` when
/// that node exists (a disk without GPT names, under a printed warning),
/// else an error naming what was looked for.
#[cfg(target_os = "linux")]
fn resolve_partition(console: &mut BootConsole, disk: Option<&str>, names: &[&str], legacy: &str) -> Result<std::path::PathBuf, Box<dyn std::error::Error>> {
    const WAIT: std::time::Duration = std::time::Duration::from_secs(5);
    if let Some(disk) = disk {
        return match embra_boot::partitions::wait_for_partition_on(disk, names, WAIT) {
            Some((name, path)) => {
                say!(console, "partition '{name}' is {}", path.display());
                Ok(path)
            }
            None => Err(format!(
                "disk {disk}, which the boot menu was read from, has no partition named {} after {}s; another disk's is never taken in its place",
                names.join(" or "),
                WAIT.as_secs()
            )
            .into()),
        };
    }
    if let Some((name, path)) = embra_boot::partitions::wait_for_partition(names, WAIT) {
        say!(console, "partition '{name}' is {}", path.display());
        return Ok(path);
    }
    if std::path::Path::new(legacy).exists() {
        say!(console, "WARNING: no partition named {} within {}s; falling back to {legacy}", names.join(" or "), WAIT.as_secs());
        return Ok(std::path::PathBuf::from(legacy));
    }
    Err(format!("no partition named {} appeared within {}s, and {legacy} does not exist", names.join(" or "), WAIT.as_secs()).into())
}

#[cfg(test)]
mod free_initramfs_tests {
    use super::free_initramfs;
    use std::path::Path;

    /// A stand-in initramfs: the new root's tree stays whole, everything
    /// else goes, and the bytes of what went are counted.
    #[test]
    fn the_initramfs_is_freed_around_the_new_root() {
        let dir = std::env::temp_dir().join(format!("embra-init-free-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for d in ["mnt/root/embra/state", "mnt/other", "lib/firmware/i915", "kernel/x86/microcode", "dev", "proc", "sys"] {
            std::fs::create_dir_all(dir.join(d)).unwrap();
        }
        std::fs::write(dir.join("init"), vec![7u8; 4096]).unwrap();
        std::fs::write(dir.join("lib/firmware/i915/guc.bin"), vec![1u8; 10_000]).unwrap();
        std::fs::write(dir.join("kernel/x86/microcode/GenuineIntel.bin"), vec![2u8; 6_000]).unwrap();
        std::fs::write(dir.join("mnt/other/stale"), vec![3u8; 100]).unwrap();
        std::fs::write(dir.join("mnt/root/embra/state/keep"), b"the new root").unwrap();
        let freed = free_initramfs(&dir, &dir.join("mnt/root")).unwrap();
        assert_eq!(freed, 4096 + 10_000 + 6_000 + 100);
        assert!(dir.join("mnt/root/embra/state/keep").exists(), "the new root is untouched");
        for gone in ["init", "lib", "kernel", "dev", "proc", "sys", "mnt/other"] {
            assert!(!dir.join(gone).exists(), "{gone} should be gone");
        }
        assert!(Path::new(&dir.join("mnt")).exists(), "the new root's parent stays");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(all(test, target_os = "linux"))]
mod embrad_environment_tests {
    use super::embrad_environment;
    use std::ffi::{CString, OsString};

    /// embrad starts with the kernel's HOME and TERM, as `KEY=value`, and
    /// with nothing else of what the boot line carried: the loader's
    /// variables and a PATH stay behind with the rest, named on the console
    /// without their values.
    #[test]
    fn embrad_starts_with_the_kept_variables_alone() {
        let os = |s: &str| OsString::from(s);
        let (env, left) = embrad_environment(vec![
            (os("HOME"), os("/")),
            (os("LD_PRELOAD"), os("/embra/workspace/x.so")),
            (os("TERM"), os("linux")),
            (os("GLIBC_TUNABLES"), os("glibc.rtld.optional_static_tls=1")),
            (os("ANTHROPIC_API_KEY"), os("not-a-key")),
        ]);
        assert_eq!(env, vec![CString::new("HOME=/").unwrap(), CString::new("TERM=linux").unwrap()]);
        assert_eq!(left, ["LD_PRELOAD", "GLIBC_TUNABLES", "ANTHROPIC_API_KEY"]);
        let (env, left) = embrad_environment(vec![(os("PATH"), os("/embra/workspace/bin:/bin"))]);
        assert_eq!((env.len(), left), (0, vec!["PATH".to_string()]), "a boot line's PATH is not kept");
    }

    /// The exec hands embrad that environment, never its own: `execv`
    /// would pass the whole of it on.
    #[test]
    fn the_exec_of_embrad_passes_the_kept_environment() {
        let main = include_str!("main.rs");
        let body = &main[main.find("fn switch_and_exec(").unwrap()..];
        let body = &body[..body.find("\n}\n").unwrap()];
        assert!(body.contains("let (env, left) = embrad_environment(std::env::vars_os());"));
        assert!(body.contains("execve(&embrad, &args, &env)?;"));
        // Split, so that this line is not the match.
        assert!(!main.contains(concat!("exec", "v(&")), "no exec that hands on the whole environment");
    }
}
