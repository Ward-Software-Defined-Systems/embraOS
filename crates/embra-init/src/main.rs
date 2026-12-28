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

mod volumes;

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
        eprintln!("[embra-init]      was read from, embra.esp=<identifier>; without it the one disk that carries the name, the");
        eprintln!("[embra-init]      Phase 1 name rootfs, then /dev/vda2) → /mnt/root");
        eprintln!("[embra-init]   3. Find STATE and DATA (GPT names state and data on that disk, then /dev/vda4 and /dev/vda5,");
        eprintln!("[embra-init]      which are mounted only when plain) and tell each: plain ext4 or LUKS2 (cryptsetup's dump)");
        eprintln!("[embra-init]   4. Mount them → /mnt/root/embra/state and /mnt/root/embra/data: plain ones as they are (a check");
        eprintln!("[embra-init]      first for one that says it has errors), encrypted ones after the disk passphrase, typed at");
        eprintln!("[embra-init]      the display or the serial line (the slot's cryptsetup, run in its root); an encryption under");
        eprintln!("[embra-init]      way, or embra.mode=encrypt: neither mounted, tmpfs in their place, the mark for embrad");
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

/// What `/run` is mounted with in the boots that need it here: the limit
/// embrad's own mount of it has (`mount.rs::mount_options`), and the mode
/// every tmpfs of the initramfs gets, its root being root's alone to write.
/// A tmpfs mounted without a mode is 1777, and root writes fixed names into
/// each of these: a program of another user that could make a name there
/// made the one root would write next (embrad sets the modes again,
/// `mount::TMPFS_ROOTS`).
#[cfg_attr(not(target_os = "linux"), expect(dead_code, reason = "the mounts are the initramfs's, on Linux"))]
const ROOTS_ALONE: &str = "size=25%,nr_inodes=64k,mode=0755";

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
    // the disk that holds it: a disk that does not appear stops the boot. A
    // line that names none has the slot's name alone: the one disk that
    // carries it is the boot's, and two of them stop the boot.
    let booted = cmdline.slot()?;
    let rootfs_names: Vec<&str> = match booted {
        Some(s) => vec![s.partition_name()],
        None => vec![Slot::A.partition_name(), slot::LEGACY_ROOTFS_PARTITION],
    };
    match booted {
        Some(s) => say!(console, "Waiting for block devices (slot {s})..."),
        None => say!(console, "Waiting for block devices (no slot on the kernel line)..."),
    }
    let named = boot_disk(console, &cmdline, &rootfs_names)?;
    let (rootfs_dev, by_legacy) = resolve_partition(console, named.as_deref(), &rootfs_names, "/dev/vda2")?;
    // STATE and DATA are the slot's disk's, whichever way that was found; a
    // slot taken by its legacy node says nothing of a disk.
    let disk = match named {
        None if !by_legacy => disk_of_the_slot(console, &rootfs_names)?,
        named => named,
    };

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

    // Steps 3 and 4: STATE and DATA. Each is told by its first bytes, and a
    // LUKS2 one by cryptsetup's own dump (`volumes`, stage C of the plan of
    // 2026-12-05). Two plain volumes are mounted as they always were, with
    // nothing else run for them unless one says it has errors. The
    // fallback names /dev/vda4 and /dev/vda5 are the five-partition
    // layout's, and a volume found by them is mounted only when plain.
    // Each partition's line is said where a boot of two plain volumes has
    // always said it, just before its mount, and before anything else on
    // every other boot.
    let (state_dev, state_legacy, state_line) = find_partition(disk.as_deref(), &[slot::STATE_PARTITION], "/dev/vda4")?;
    let (data_dev, data_legacy, data_line) = find_partition(disk.as_deref(), &[slot::DATA_PARTITION], "/dev/vda5")?;
    let mut view = View::default();
    let state = look(&mut view, "STATE", &state_dev, state_legacy)?;
    let data = look(&mut view, "DATA", &data_dev, data_legacy)?;
    let encrypt_line = cmdline.mode().ok() == Some(BootMode::Encrypt);
    let boot = volumes::decide(state, data, encrypt_line);
    if boot != volumes::Boot::Plain {
        say!(console, "{state_line}");
        say!(console, "{data_line}");
    }
    match boot {
        volumes::Boot::Plain => {
            say!(console, "{state_line}");
            mount_volume(console, &mut view, "STATE", &state_dev, "state")?;
            say!(console, "{data_line}");
            mount_volume(console, &mut view, "DATA", &data_dev, "data")?;
        }
        volumes::Boot::Unlock => unlock_and_mount(console, &mut view, &state_dev, &data_dev)?,
        volumes::Boot::Encrypting(asked) => encryption_boot(console, &mut view, &asked)?,
        volumes::Boot::Refused(why) => return Err(why.into()),
    }
    view.take_away()?;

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
    for (sub, size) in [("state", "size=64M,mode=0755"), ("data", "size=256M,mode=0755")] {
        let path = format!("{NEWROOT}/embra/{sub}");
        std::fs::create_dir_all(&path)?;
        mount(Some("tmpfs"), path.as_str(), Some("tmpfs"), DATA_FLAGS, Some(size))?;
    }
    say!(console, "STATE and DATA are tmpfs for this boot: nothing of it persists");

    // The medium moves under the new root; embrad's own /run mount is
    // skipped when /run is mounted already, so it survives.
    let run = format!("{NEWROOT}/run");
    std::fs::create_dir_all(&run)?;
    mount(Some("tmpfs"), run.as_str(), Some("tmpfs"), MsFlags::MS_NOSUID | MsFlags::MS_NODEV, Some(ROOTS_ALONE))?;
    let media_in_root = format!("{NEWROOT}/run/embra/media");
    std::fs::create_dir_all(&media_in_root)?;
    mount(Some(MEDIA), media_in_root.as_str(), None::<&str>, MsFlags::MS_MOVE, None::<&str>)?;
    say!(console, "The medium stays mounted at /run/embra/media for the installer");

    switch_and_exec(console)
}

/// The view of the root cryptsetup and e2fsck are given in the initramfs:
/// a tmpfs on its /run (cryptsetup's locks, the encryption's mark; kept,
/// and embrad then mounts none of its own, as in the install boot) and
/// /dev, /proc and /sys bound into it for the calls, taken away again
/// before the switch moves the real ones there. Set up on the first call
/// alone: a boot of two plain volumes without errors sets up none.
#[cfg(target_os = "linux")]
#[derive(Default)]
struct View {
    run: bool,
    bound: bool,
}

/// What the view binds into the root, in the order it binds them.
#[cfg_attr(not(target_os = "linux"), expect(dead_code, reason = "the view is the initramfs's, on Linux"))]
const VIEW_BOUND: [&str; 3] = ["dev", "proc", "sys"];

#[cfg(target_os = "linux")]
impl View {
    fn up(&mut self) -> Result<(), Box<dyn std::error::Error>> {
        use nix::mount::{mount, MsFlags};
        if !self.run {
            let run = format!("{NEWROOT}/run");
            mount(Some("tmpfs"), run.as_str(), Some("tmpfs"), MsFlags::MS_NOSUID | MsFlags::MS_NODEV, Some(ROOTS_ALONE))
                .map_err(|e| format!("mount tmpfs on {run}: {e}"))?;
            self.run = true;
        }
        if !self.bound {
            for d in VIEW_BOUND {
                let target = format!("{NEWROOT}/{d}");
                mount(Some(format!("/{d}").as_str()), target.as_str(), None::<&str>, MsFlags::MS_BIND, None::<&str>)
                    .map_err(|e| format!("bind /{d} on {target}: {e}"))?;
            }
            self.bound = true;
        }
        Ok(())
    }

    /// The bind mounts go, in the reverse order; /run stays.
    fn take_away(&mut self) -> Result<(), Box<dyn std::error::Error>> {
        if self.bound {
            for d in VIEW_BOUND.iter().rev() {
                let target = format!("{NEWROOT}/{d}");
                nix::mount::umount2(target.as_str(), nix::mount::MntFlags::MNT_DETACH).map_err(|e| format!("unmount {target}: {e}"))?;
            }
            self.bound = false;
        }
        Ok(())
    }

    fn root() -> &'static std::path::Path {
        std::path::Path::new(NEWROOT)
    }

    /// cryptsetup's working directory, inside the root.
    fn dir() -> &'static std::path::Path {
        std::path::Path::new("/run")
    }
}

/// One volume, as the boot sees it: its first bytes, and for a LUKS2 one
/// cryptsetup's dump (run from the slot's root). A volume found by the
/// fallback name is taken only as plain ext4.
#[cfg(target_os = "linux")]
fn look(view: &mut View, name: &str, dev: &std::path::Path, legacy: bool) -> Result<volumes::Volume, Box<dyn std::error::Error>> {
    use embra_boot::luks::{self, VolumeKind};
    use volumes::Volume;
    let first = luks::first_bytes(dev).map_err(|e| format!("{name}: {} cannot be read: {e}", dev.display()))?;
    let kind = luks::classify(&first);
    if legacy && !matches!(kind, VolumeKind::Ext4 { .. }) {
        return Err(format!("{name} was found by the fallback name {}, and a volume found that way is mounted only when it is plain ext4", dev.display()).into());
    }
    Ok(match kind {
        VolumeKind::Ext4 { errors, encrypting } => Volume::Plain { errors, encrypting },
        VolumeKind::Luks1 => Volume::Luks1,
        VolumeKind::Other => Volume::Other,
        VolumeKind::Luks2 => {
            view.up()?;
            let dev_s = dev.to_string_lossy();
            let out = luks::command(View::root(), View::dir(), &["luksDump", "--dump-json-metadata", &dev_s])
                .stdin(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .output()
                .map_err(|e| format!("{} could not be started from the slot's root: {e}", luks::CRYPTSETUP))?;
            if out.status.success() {
                Volume::Luks2 { unfinished: luks::dump_says_reencrypting(&String::from_utf8_lossy(&out.stdout)) }
            } else {
                Volume::Luks2Unreadable
            }
        }
    })
}

/// e2fsck -p on a volume whose ext4 says it has errors (resize2fs sets that
/// while it works: a cut during the encryption's shrink leaves it). A
/// volume e2fsck cannot set right is mounted all the same, as before.
#[cfg(target_os = "linux")]
fn check_if_flagged(console: &mut BootConsole, view: &mut View, name: &str, dev: &std::path::Path) -> Result<(), Box<dyn std::error::Error>> {
    use embra_boot::luks::{self, VolumeKind};
    let Ok(first) = luks::first_bytes(dev) else { return Ok(()) };
    if !matches!(luks::classify(&first), VolumeKind::Ext4 { errors: true, .. }) {
        return Ok(());
    }
    view.up()?;
    say!(console, "{name}'s filesystem says it has errors: checking it (e2fsck -p)");
    let status = luks::tool(luks::E2FSCK, View::root(), View::dir())
        .arg("-p")
        .arg(dev)
        .stdin(std::process::Stdio::null())
        .status()
        .map_err(|e| format!("{} could not be started from the slot's root: {e}", luks::E2FSCK))?;
    match status.code() {
        Some(0) => say!(console, "{name}: e2fsck found nothing to fix"),
        Some(c @ (1 | 2)) => say!(console, "{name}: e2fsck fixed its errors (exit {c})"),
        c => say!(
            console,
            "{name}: e2fsck could not fix every error ({}); it is mounted as it is, as before",
            c.map(|c| format!("exit {c}")).unwrap_or_else(|| "no exit code".into())
        ),
    }
    Ok(())
}

/// A volume mounted where it goes, checked first when it says it has errors.
#[cfg(target_os = "linux")]
fn mount_volume(console: &mut BootConsole, view: &mut View, name: &str, dev: &std::path::Path, sub: &str) -> Result<(), Box<dyn std::error::Error>> {
    check_if_flagged(console, view, name, dev)?;
    let path = format!("{NEWROOT}/embra/{sub}");
    std::fs::create_dir_all(&path)?;
    say!(console, "Mounting {name} partition from {} (nosuid,nodev,noexec)", dev.display());
    nix::mount::mount(Some(dev), path.as_str(), Some("ext4"), DATA_FLAGS, None::<&str>)?;
    Ok(())
}

/// The block device of an open mapping: `/dev/mapper/<name>`, which
/// libdevmapper makes itself, or the `dm-N` sysfs names it by.
#[cfg(target_os = "linux")]
fn mapping_device(mapping: &str) -> std::path::PathBuf {
    let node = std::path::Path::new("/dev/mapper").join(mapping);
    if node.exists() {
        return node;
    }
    std::fs::read_dir("/sys/class/block")
        .ok()
        .and_then(|entries| {
            entries.flatten().find(|e| std::fs::read_to_string(e.path().join("dm/name")).is_ok_and(|n| n.trim() == mapping)).map(|e| std::path::Path::new("/dev").join(e.file_name()))
        })
        .unwrap_or(node)
}

/// cryptsetup's open of one volume, the passphrase on its standard input.
#[cfg(target_os = "linux")]
fn open_volume(dev: &std::path::Path, mapping: &str, secret: &embra_boot::console::Secret) -> (embra_boot::luks::Outcome, String) {
    use embra_boot::luks::{self, Outcome};
    use std::io::Write;
    use std::process::Stdio;
    let dev_s = dev.to_string_lossy();
    let child = luks::command(View::root(), View::dir(), &["open", "--type", "luks2", "--disable-keyring", "--key-file", "-", &dev_s, mapping])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn();
    let mut child = match child {
        Ok(c) => c,
        Err(e) => return (Outcome::Failed(None), format!("{} could not be started from the slot's root: {e}", luks::CRYPTSETUP)),
    };
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(secret.as_bytes());
    }
    match child.wait_with_output() {
        Ok(out) => {
            let stderr = String::from_utf8_lossy(&out.stderr);
            let why = stderr.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("").trim().to_string();
            (luks::outcome(out.status.code()), why)
        }
        Err(e) => (Outcome::Failed(None), format!("cryptsetup could not be waited for: {e}")),
    }
}

/// Both volumes opened with the disk passphrase (`volumes::unlock`), then
/// mounted from their mappings, each checked first when it says it has
/// errors.
#[cfg(target_os = "linux")]
fn unlock_and_mount(console: &mut BootConsole, view: &mut View, state_dev: &std::path::Path, data_dev: &std::path::Path) -> Result<(), Box<dyn std::error::Error>> {
    use embra_boot::luks;
    view.up()?;
    let volumes = [(state_dev, luks::STATE_MAPPING), (data_dev, luks::DATA_MAPPING)];
    let mut prompt = BootConsole::open_interactive();
    {
        let mut say_line = |l: &str| say!(console, "{l}");
        volumes::unlock(
            &["STATE", "DATA"],
            &mut || prompt.prompt_secret(volumes::PROMPT).ok().flatten(),
            &mut |i, secret| open_volume(volumes[i].0, volumes[i].1, secret),
            &mut say_line,
        )?;
    }
    for ((_, mapping), (name, sub)) in volumes.iter().zip([("STATE", "state"), ("DATA", "data")]) {
        let dev = mapping_device(mapping);
        say!(console, "{name} is open as {}", dev.display());
        mount_volume(console, view, name, &dev, sub)?;
    }
    Ok(())
}

/// An encryption boot: STATE and DATA are tmpfs, as in the install boot,
/// the volumes are not mounted, and `luks::RESUME_MARK` under the root's
/// /run tells embrad to run the updater's encryption whatever the kernel
/// line says.
#[cfg(target_os = "linux")]
fn encryption_boot(console: &mut BootConsole, view: &mut View, asked: &volumes::Asked) -> Result<(), Box<dyn std::error::Error>> {
    use nix::mount::mount;
    view.up()?;
    match asked {
        volumes::Asked::Menu => say!(console, "Encryption boot: chosen in the boot menu (embra.mode=encrypt)"),
        volumes::Asked::Volumes(why) => say!(console, "Encryption boot: {why}"),
    }
    for (sub, size) in [("state", "size=64M,mode=0755"), ("data", "size=256M,mode=0755")] {
        let path = format!("{NEWROOT}/embra/{sub}");
        std::fs::create_dir_all(&path)?;
        mount(Some("tmpfs"), path.as_str(), Some("tmpfs"), DATA_FLAGS, Some(size))?;
    }
    let mark = format!("{NEWROOT}{}", embra_boot::luks::RESUME_MARK);
    if let Some(dir) = std::path::Path::new(&mark).parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(&mark, volumes::mark_text(asked)).map_err(|e| format!("the encryption's mark {mark}: {e}"))?;
    say!(console, "STATE and DATA are tmpfs for this boot and the volumes are not mounted: embrad runs the encryption");
    Ok(())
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
        Some("size=512M,mode=0755"),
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
/// disk). A partition that no disk here holds is an error: GRUB and the
/// kernel read the same table, so the disk that was started is not there,
/// and any other that carries `rootfs_names` is another installation.
#[cfg(target_os = "linux")]
fn boot_disk(console: &mut BootConsole, cmdline: &embra_boot::Cmdline, rootfs_names: &[&str]) -> Result<Option<String>, String> {
    use embra_boot::partitions::{self, BootDisk};
    // A disk on USB appears seconds after the kernel starts: the wait is the
    // one the installer gives its medium. A disk that is there costs none.
    const WAIT: std::time::Duration = std::time::Duration::from_secs(30);
    let Some(named) = cmdline.boot_partition() else { return Ok(None) };
    match partitions::wait_for_boot_disk(named, WAIT) {
        BootDisk::Named(disk) => {
            say!(console, "The boot menu was read from disk {disk}: this boot's partitions are that disk's");
            Ok(Some(disk))
        }
        BootDisk::NamedOnSeveral { taken, disks } => {
            say!(
                console,
                "WARNING: {} disks hold the partition the boot menu was read from ({}): one is a copy of another. Taking {taken}, the first",
                disks.len(),
                disks.join(", ")
            );
            Ok(Some(taken))
        }
        BootDisk::NotFound => Err(partitions::no_boot_disk_refusal(named, WAIT, &carrying(rootfs_names))),
    }
}

/// The disks that carry the first of `rootfs_names` that any disk does.
#[cfg(target_os = "linux")]
fn carrying(rootfs_names: &[&str]) -> Vec<String> {
    rootfs_names.iter().map(|name| embra_boot::partitions::disks_with(name)).find(|disks| !disks.is_empty()).unwrap_or_default()
}

/// The disk of a boot whose line names none, once its slot was found by
/// name: the one disk that carries it. Two installations are an error, since
/// nothing says which of them was started.
#[cfg(target_os = "linux")]
fn disk_of_the_slot(console: &mut BootConsole, rootfs_names: &[&str]) -> Result<Option<String>, String> {
    use embra_boot::partitions::{self, BootDisk};
    for name in rootfs_names {
        match partitions::disk_with(name) {
            Ok(BootDisk::Named(disk)) => return Ok(Some(disk)),
            Ok(BootDisk::NamedOnSeveral { taken, disks }) => {
                say!(
                    console,
                    "WARNING: {} disks carry one and the same installation ({}): one is a copy of another. Taking {taken}, the first",
                    disks.len(),
                    disks.join(", ")
                );
                return Ok(Some(taken));
            }
            Ok(BootDisk::NotFound) => {}
            Err(disks) => return Err(partitions::several_disks_refusal(&disks)),
        }
    }
    Ok(None)
}

/// A partition by its GPT name ([`find_partition`]), said on both consoles;
/// `true` beside it when the legacy name (`legacy`) was taken in its place.
#[cfg(target_os = "linux")]
fn resolve_partition(console: &mut BootConsole, disk: Option<&str>, names: &[&str], legacy: &str) -> Result<(std::path::PathBuf, bool), Box<dyn std::error::Error>> {
    let (path, by_legacy, line) = find_partition(disk, names, legacy)?;
    say!(console, "{line}");
    Ok((path, by_legacy))
}

/// The partition of the first of `names` that appears within five seconds:
/// on `disk` and on no other when the boot's disk is known, where a missing
/// one is an error. Without a disk, over every disk, else `legacy` when
/// that node exists (a disk without GPT names, under a printed warning),
/// else an error naming what was looked for. Beside it whether the legacy
/// name was taken, and the line that says where it is, for the caller to say
/// where it belongs.
#[cfg(target_os = "linux")]
fn find_partition(disk: Option<&str>, names: &[&str], legacy: &str) -> Result<(std::path::PathBuf, bool, String), Box<dyn std::error::Error>> {
    const WAIT: std::time::Duration = std::time::Duration::from_secs(5);
    if let Some(disk) = disk {
        return match embra_boot::partitions::wait_for_partition_on(disk, names, WAIT) {
            Some((name, path)) => {
                let line = format!("partition '{name}' is {}", path.display());
                Ok((path, false, line))
            }
            None => Err(format!(
                "disk {disk}, which this boot is of, has no partition named {} after {}s; another disk's is never taken in its place",
                names.join(" or "),
                WAIT.as_secs()
            )
            .into()),
        };
    }
    if let Some((name, path)) = embra_boot::partitions::wait_for_partition(names, WAIT) {
        let line = format!("partition '{name}' is {}", path.display());
        return Ok((path, false, line));
    }
    if std::path::Path::new(legacy).exists() {
        let line = format!("WARNING: no partition named {} within {}s; falling back to {legacy}", names.join(" or "), WAIT.as_secs());
        return Ok((std::path::PathBuf::from(legacy), true, line));
    }
    Err(format!("no partition named {} appeared within {}s, and {legacy} does not exist", names.join(" or "), WAIT.as_secs()).into())
}

/// Every partition of a boot is one disk's. The rules are `embra_boot`'s
/// (`partitions::boot_disk_in`, `disk_with_in`); what is held here is that
/// `boot` has no way around them.
#[cfg(test)]
mod boot_disk_tests {
    /// The body of the function that begins with `head`.
    fn body(head: &str) -> &'static str {
        let src = include_str!("main.rs");
        let at = src.find(head).unwrap_or_else(|| panic!("{head}"));
        let from = &src[at..];
        &from[..from.find("\n}\n").expect("its end")]
    }

    #[test]
    fn a_boots_three_partitions_are_one_disks() {
        // The menu named a partition that no disk holds: the boot ends there.
        let named = body("\nfn boot_disk(");
        assert!(named.contains("BootDisk::NotFound => Err("), "a named disk that is not here stops the boot");
        assert_eq!(named.matches("return Ok(None)").count(), 1, "no disk is known only where the line names none");
        // It named none: the one disk that carries the slot, or none of them.
        let slots = body("\nfn disk_of_the_slot(");
        assert!(slots.contains("Err(disks) => return Err("), "two installations stop the boot");
        // STATE and DATA are looked for on that disk, once it is known.
        let boot = body("\nfn boot(");
        let order = [
            "let named = boot_disk(console, &cmdline, &rootfs_names)?;",
            "resolve_partition(console, named.as_deref(), &rootfs_names, \"/dev/vda2\")?;",
            "None if !by_legacy => disk_of_the_slot(console, &rootfs_names)?,",
            "find_partition(disk.as_deref(), &[slot::STATE_PARTITION], \"/dev/vda4\")?;",
            "find_partition(disk.as_deref(), &[slot::DATA_PARTITION], \"/dev/vda5\")?;",
        ];
        let at: Vec<usize> = order.iter().map(|o| boot.find(o).unwrap_or_else(|| panic!("{o}"))).collect();
        assert!(at.windows(2).all(|w| w[0] < w[1]), "{order:?}");
        // The slot is mounted after the disk is known, never before.
        assert!(at[2] < boot.find("Some(\"squashfs\"),").expect("the slot's mount"));
    }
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

/// The view cryptsetup is given of the root (`View`) is taken away before
/// the switch moves the real /dev, /proc and /sys there: `boot` takes it
/// away after the volumes and before `switch_and_exec`, and `take_away`
/// unmounts what `up` bound, from the same list. /run is not on it: it is
/// kept. Mounting needs root; the VM proofs read /proc/mounts.
#[cfg(test)]
mod view_tests {
    #[test]
    fn the_view_cryptsetup_is_given_of_the_root_is_taken_away_before_the_switch() {
        assert_eq!(super::VIEW_BOUND, ["dev", "proc", "sys"]);
        let src = include_str!("main.rs");
        let boot = &src[src.find("\nfn boot(").expect("boot")..];
        let boot = &boot[..boot.find("\n}\n").expect("its end")];
        let decided = boot.find("let boot = volumes::decide(").expect("the decision");
        let away = boot.find("    view.take_away()?;\n").expect("the view is taken away");
        let switch = boot.rfind("\n    switch_and_exec(console)").expect("the switch");
        assert!(decided < away && away < switch, "after the volumes, before the switch");
        let view = &src[src.find("\nimpl View {").expect("impl View")..];
        let view = &view[..view.find("\n}\n").expect("its end")];
        assert!(view.contains("for d in VIEW_BOUND {") && view.contains("for d in VIEW_BOUND.iter().rev() {"), "one list, bound and unbound");
        assert!(!view.contains("umount2(run") && !view.contains("/run\", nix::mount::MntFlags"), "/run is kept");
    }

    /// A boot of two plain volumes says its lines in the order it always
    /// did: each partition's line just before its mount (C12 of the plan
    /// of 2026-12-05: an unencrypted boot reads word for word as before).
    #[test]
    fn a_plain_boot_says_each_partition_just_before_its_mount() {
        let src = include_str!("main.rs");
        let plain = &src[src.find("        volumes::Boot::Plain => {\n").expect("the plain arm")..];
        let plain = &plain[..plain.find("\n        }\n").expect("its end")];
        let order = ["say!(console, \"{state_line}\");", "mount_volume(console, &mut view, \"STATE\"", "say!(console, \"{data_line}\");", "mount_volume(console, &mut view, \"DATA\""];
        let at: Vec<usize> = order.iter().map(|o| plain.find(o).unwrap_or_else(|| panic!("{o}"))).collect();
        assert!(at.windows(2).all(|w| w[0] < w[1]), "{order:?}");
        assert!(src.contains("    if boot != volumes::Boot::Plain {\n        say!(console, \"{state_line}\");\n        say!(console, \"{data_line}\");\n    }\n"), "every other boot says both first");
    }

    /// Every tmpfs the initramfs mounts names its root's mode, root's alone
    /// to write: the ephemeral tmpfs, `/run` in the boots that mount it
    /// here, and STATE and DATA in the two boots that put a tmpfs in their
    /// place. One mounted without a mode is 1777: every user's to write,
    /// with root's fixed names in it.
    #[test]
    fn every_tmpfs_the_initramfs_mounts_is_roots_alone_to_write() {
        let code = include_str!("main.rs").split("\n#[cfg(test)]\nmod ").next().unwrap();
        assert_eq!(code.matches("Some(\"tmpfs\"),").count(), 10, "five mounts, each naming tmpfs as its source and its type");
        let without = code.lines().filter(|line| line.contains("Some(\"tmpfs\")") && line.contains("None::<&str>")).count();
        assert_eq!(without, 0, "none is mounted without its options");
        assert_eq!(code.matches("\"size=").count(), 6, "STATE and DATA twice, the ephemeral tmpfs, and /run");
        assert_eq!(code.matches(",mode=0755\"").count(), 6, "every size comes with the mode");
        assert_eq!(code.matches("Some(ROOTS_ALONE))").count(), 2, "/run, in the install boot and in the view");
        assert_eq!(code.matches("DATA_FLAGS, Some(size))?;").count(), 2);
        assert!(code.contains("Some(\"size=512M,mode=0755\"),"), "the ephemeral tmpfs");
        // The same limits as embrad's own mount of it (`mount.rs`).
        assert_eq!(crate::ROOTS_ALONE, "size=25%,nr_inodes=64k,mode=0755");
        assert!(include_str!("../../embrad/src/mount.rs").contains("assert_eq!(mount_options(\"/run\"), \"size=25%,nr_inodes=64k,mode=0755\");"));
    }

    /// An encryption boot puts tmpfs where STATE and DATA go, mounts no
    /// volume, and leaves the mark under the root's /run, which the view
    /// keeps, with the text that says who asked.
    #[test]
    fn an_encryption_boot_mounts_neither_volume_and_leaves_its_mark() {
        let src = include_str!("main.rs");
        let f = &src[src.find("\nfn encryption_boot(").expect("encryption_boot")..];
        let f = &f[..f.find("\n}\n").expect("its end")];
        assert!(f.contains("for (sub, size) in [(\"state\", \"size=64M,mode=0755\"), (\"data\", \"size=256M,mode=0755\")] {"), "tmpfs for both");
        assert!(f.contains("mount(Some(\"tmpfs\"), path.as_str(), Some(\"tmpfs\"), DATA_FLAGS, Some(size))?;"));
        assert!(!f.contains("mount_volume(") && !f.contains("open_volume(") && !f.contains("Some(\"ext4\")"), "no volume mounted or opened");
        assert!(f.contains("format!(\"{NEWROOT}{}\", embra_boot::luks::RESUME_MARK)") && f.contains("std::fs::write(&mark, volumes::mark_text(asked))"), "the mark, under the root");
        assert!(f.find("view.up()?;").expect("the view, for /run") < f.find("std::fs::write(&mark").unwrap(), "/run is there before the mark");
        assert_eq!(embra_boot::luks::RESUME_MARK, "/run/embra/encrypt-resume");
    }
}
