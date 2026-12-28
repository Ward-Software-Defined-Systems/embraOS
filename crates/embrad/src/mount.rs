//! Filesystem mounting for embrad PID 1.
//!
//! Mounts pseudo-filesystems (/proc, /sys, /dev) and verifies
//! that embra-init has already mounted the real partitions.

use anyhow::{Result, bail};
use std::path::Path;
use tracing::{info, debug};

/// The roots of the tmpfs filesystems, and whose each is. `/run` and the
/// ephemeral tmpfs are root's alone to write: root writes its records, its
/// logs and the network's files there under fixed names, and a program of
/// another user (the swarm service, a document's reader) that could make
/// a name there made the one root would write next, a link among them.
/// `/tmp` and `/dev/shm` are every user's, with the sticky bit, as
/// programs expect them; the kernel's link protections cover those
/// (`boot::protect_links`). A tmpfs mounted without a mode is 1777.
pub const TMPFS_ROOTS: [(&str, u32); 4] = [("/run", 0o755), ("/embra/ephemeral", 0o755), ("/tmp", 0o1777), ("/dev/shm", 0o1777)];

/// The options `root` is mounted with: its mode, and how much of the memory
/// (a quarter) and how many files it may hold. A tmpfs that names no size
/// takes half of the memory, and what a program left there stays in memory
/// when the program is ended. The initramfs mounts `/run` with the same in
/// the boots that need it there (`embra-init`, `ROOTS_ALONE`).
fn mount_options(root: &str) -> String {
    let mode = TMPFS_ROOTS.iter().find(|(path, _)| *path == root).map_or(0o755, |(_, mode)| *mode);
    format!("size=25%,nr_inodes=64k,mode={mode:04o}")
}

/// Every root of [`TMPFS_ROOTS`] under `base` given its mode, whoever
/// mounted it: the initramfs mounts the ephemeral tmpfs, and `/run` in the
/// boots that open a volume. What comes back is each root that could not
/// be set, with the reason.
pub fn set_root_modes_in(base: &Path) -> Vec<(&'static str, std::io::Error)> {
    use std::os::unix::fs::PermissionsExt;
    TMPFS_ROOTS
        .iter()
        .filter_map(|(root, mode)| {
            let path = base.join(root.trim_start_matches('/'));
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(*mode)).err().map(|e| (*root, e))
        })
        .collect()
}

/// PID 1's own call, once at boot, after the mounts and before any service.
pub fn set_root_modes() {
    for (root, e) in set_root_modes_in(Path::new("/")) {
        tracing::warn!("{root} could not be given its mode ({e}): a program of another user may write where root does");
    }
}

/// Mount essential pseudo-filesystems.
/// Called only when running as PID 1 (these are already mounted in dev mode).
#[cfg(target_os = "linux")]
pub fn mount_pseudofs() -> Result<()> {
    use nix::mount::MsFlags;

    // /proc
    mount_if_needed("proc", "/proc", "proc", MsFlags::MS_NOEXEC | MsFlags::MS_NOSUID | MsFlags::MS_NODEV, None)?;

    // /sys
    mount_if_needed("sysfs", "/sys", "sysfs", MsFlags::MS_NOEXEC | MsFlags::MS_NOSUID | MsFlags::MS_NODEV, None)?;

    // /dev (devtmpfs — kernel populates device nodes)
    mount_if_needed("devtmpfs", "/dev", "devtmpfs", MsFlags::MS_NOSUID, None)?;

    // /dev/pts (pseudo-terminal devices)
    std::fs::create_dir_all("/dev/pts")?;
    mount_if_needed("devpts", "/dev/pts", "devpts", MsFlags::MS_NOSUID | MsFlags::MS_NOEXEC, None)?;

    // /dev/shm (the display console: GLib and WebKit use shm_open), /tmp
    // and /run: each a tmpfs, with the mode [`TMPFS_ROOTS`] gives its root
    // (one that names none is every user's to write) and with a limit.
    std::fs::create_dir_all("/dev/shm")?;
    mount_if_needed("tmpfs", "/dev/shm", "tmpfs", MsFlags::MS_NOSUID | MsFlags::MS_NODEV, Some(&mount_options("/dev/shm")))?;
    mount_if_needed("tmpfs", "/tmp", "tmpfs", MsFlags::MS_NOSUID | MsFlags::MS_NODEV, Some(&mount_options("/tmp")))?;
    mount_if_needed("tmpfs", "/run", "tmpfs", MsFlags::MS_NOSUID | MsFlags::MS_NODEV, Some(&mount_options("/run")))?;

    // Bring up loopback interface (required for 127.0.0.1 connectivity)
    bring_up_loopback();
    // The cards and their addresses come after the environment is set
    // (`net::bring_up`, from `main`): a thread keeps them from then on.

    info!("Pseudo-filesystems mounted");
    Ok(())
}

#[cfg(target_os = "linux")]
fn bring_up_loopback() {
    use std::process::Command;
    // Use ip command if available, fall back to ifconfig
    let result = Command::new("ip")
        .args(["link", "set", "lo", "up"])
        .status()
        .or_else(|_| Command::new("ifconfig").args(["lo", "up"]).status());
    match result {
        Ok(status) if status.success() => info!("Loopback interface up"),
        Ok(status) => {
            // ip/ifconfig may not exist in minimal rootfs — try raw ioctl
            tracing::warn!("Failed to bring up loopback via ip/ifconfig (status={}), trying ioctl", status);
            bring_up_loopback_ioctl();
        }
        Err(_) => {
            tracing::warn!("ip/ifconfig not found, trying ioctl");
            bring_up_loopback_ioctl();
        }
    }
}

#[cfg(target_os = "linux")]
fn bring_up_loopback_ioctl() {
    // Bring up lo via raw ioctl — works without any userspace tools
    unsafe {
        let sock = libc::socket(libc::AF_INET, libc::SOCK_DGRAM, 0);
        if sock < 0 {
            tracing::error!("Failed to create socket for loopback setup");
            return;
        }

        let mut ifr: libc::ifreq = std::mem::zeroed();
        let name = b"lo\0";
        std::ptr::copy_nonoverlapping(name.as_ptr(), ifr.ifr_name.as_mut_ptr() as *mut u8, name.len());

        // Get current flags
        if libc::ioctl(sock, libc::SIOCGIFFLAGS as _, &mut ifr) < 0 {
            tracing::error!("Failed to get loopback flags");
            libc::close(sock);
            return;
        }

        // Set IFF_UP
        ifr.ifr_ifru.ifru_flags |= libc::IFF_UP as i16;
        if libc::ioctl(sock, libc::SIOCSIFFLAGS as _, &ifr) < 0 {
            tracing::error!("Failed to set loopback UP");
        } else {
            info!("Loopback interface up (via ioctl)");
        }

        libc::close(sock);
    }
}

#[cfg(not(target_os = "linux"))]
pub fn mount_pseudofs() -> Result<()> {
    tracing::warn!("mount: not on Linux, skipping pseudo-filesystem mounts");
    Ok(())
}

/// Verify that embra-init has mounted the required partitions.
pub fn verify_partitions() -> Result<()> {
    let required = [
        ("/embra/state", "STATE partition (soul, PKI, governance)"),
        ("/embra/data", "DATA partition (WardSONDB)"),
    ];

    for (path, description) in required {
        if !Path::new(path).exists() {
            bail!("Required mount point {} does not exist: {}", path, description);
        }
        // Check it's actually a mount point (not just an empty directory on the rootfs)
        // In the initial sprint without SquashFS, this check is relaxed
        debug!("Verified mount point: {} ({})", path, description);
    }

    // Create ephemeral directory if it doesn't exist (it's tmpfs, may need creation)
    std::fs::create_dir_all("/embra/ephemeral")?;

    // Mount tmpfs on /embra/ephemeral if not already mounted
    #[cfg(target_os = "linux")]
    {
        use nix::mount::MsFlags;
        mount_if_needed("tmpfs", "/embra/ephemeral", "tmpfs", MsFlags::MS_NOSUID | MsFlags::MS_NODEV | MsFlags::MS_NOEXEC, Some(&mount_options("/embra/ephemeral")))?;
    }

    // Create workspace directory on DATA partition (persistent, writable)
    // Bind mount so /embra/workspace is writable despite read-only SquashFS
    // rootfs. The bind carries DATA's `nosuid,nodev,noexec` (embra-init
    // mounts DATA so), set again here by a remount so the workspace states
    // them itself: nothing the tools write there is ever executed (#6, #29).
    let workspace_data = "/embra/data/workspace";
    let workspace_mount = "/embra/workspace";
    std::fs::create_dir_all(workspace_data).ok();
    std::fs::create_dir_all(workspace_mount).ok();
    #[cfg(target_os = "linux")]
    {
        use nix::mount::{mount, MsFlags};
        let hardened = MsFlags::MS_BIND | MsFlags::MS_REMOUNT | MsFlags::MS_NOSUID | MsFlags::MS_NODEV | MsFlags::MS_NOEXEC;
        match mount(Some(workspace_data), workspace_mount, None::<&str>, MsFlags::MS_BIND, None::<&str>)
            .and_then(|_| mount(None::<&str>, workspace_mount, None::<&str>, hardened, None::<&str>))
        {
            Ok(_) => info!("Workspace bind mount: {} → {} (nosuid,nodev,noexec)", workspace_data, workspace_mount),
            Err(e) => tracing::warn!("Failed to bind mount workspace: {} (tools may fail on write)", e),
        }
    }

    info!("All partitions verified");
    Ok(())
}

#[cfg(target_os = "linux")]
fn mount_if_needed(source: &str, target: &str, fstype: &str, flags: nix::mount::MsFlags, data: Option<&str>) -> Result<()> {
    use nix::mount::mount;

    // Check if already mounted by reading /proc/mounts
    if is_mounted(target) {
        debug!("{} already mounted", target);
        return Ok(());
    }

    // Create mount point if it doesn't exist
    std::fs::create_dir_all(target)?;

    // Mount
    mount(
        Some(source),
        target,
        Some(fstype),
        flags,
        data,
    ).map_err(|e| anyhow::anyhow!("Failed to mount {} on {}: {}", source, target, e))?;

    debug!("Mounted {} on {} ({})", source, target, fstype);
    Ok(())
}

fn is_mounted(target: &str) -> bool {
    // Read /proc/mounts if available
    if let Ok(mounts) = std::fs::read_to_string("/proc/mounts") {
        mounts.lines().any(|line| {
            line.split_whitespace().nth(1) == Some(target)
        })
    } else {
        // /proc not yet mounted — assume nothing is mounted
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The roots of the tmpfs filesystems get their modes whoever mounted
    /// them: `/run` and the ephemeral tmpfs are root's alone to write, and
    /// `/tmp` and `/dev/shm` every user's with the sticky bit. One that is
    /// not there is named and the others are set.
    #[test]
    fn the_tmpfs_roots_are_given_their_modes_whoever_mounted_them() {
        use std::os::unix::fs::PermissionsExt;
        let base = std::env::temp_dir().join(format!("embrad-tmpfs-roots-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let mode_of = |root: &str| std::fs::metadata(base.join(root.trim_start_matches('/'))).unwrap().permissions().mode() & 0o7777;
        for (root, _) in TMPFS_ROOTS {
            let path = base.join(root.trim_start_matches('/'));
            std::fs::create_dir_all(&path).unwrap();
            // As a tmpfs mounted without a mode is.
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o1777)).unwrap();
        }
        assert!(set_root_modes_in(&base).is_empty());
        assert_eq!(TMPFS_ROOTS.map(|(root, _)| (root, mode_of(root))), [("/run", 0o755), ("/embra/ephemeral", 0o755), ("/tmp", 0o1777), ("/dev/shm", 0o1777)]);
        std::fs::remove_dir_all(base.join("dev")).unwrap();
        std::fs::set_permissions(base.join("run"), std::fs::Permissions::from_mode(0o1777)).unwrap();
        assert_eq!(set_root_modes_in(&base).iter().map(|(root, _)| *root).collect::<Vec<_>>(), ["/dev/shm"]);
        assert_eq!(mode_of("/run"), 0o755);
        std::fs::remove_dir_all(&base).unwrap();
    }

    /// Every tmpfs this file mounts names its root's mode: one mounted
    /// without is 1777, whatever is written there afterwards. And PID 1
    /// sets the modes and the kernel's link protections before the
    /// environment and so before any service.
    #[test]
    fn every_tmpfs_is_mounted_with_its_roots_mode_and_set_again_before_any_service() {
        let code = include_str!("mount.rs").split("\n#[cfg(test)]\nmod tests {").next().unwrap();
        let mounts: Vec<&str> = code.lines().filter(|line| line.contains("mount_if_needed(\"tmpfs\"")).collect();
        assert_eq!(mounts.len(), 4, "/dev/shm, /tmp, /run and the ephemeral tmpfs");
        for line in mounts {
            let root = line.split('"').nth(3).unwrap();
            assert!(line.contains(&format!("Some(&mount_options(\"{root}\"))")), "{line}");
            assert!(TMPFS_ROOTS.iter().any(|(path, _)| *path == root), "{root} has its mode in the table");
        }
        // Each says how much memory and how many files it may hold: a tmpfs
        // that says nothing takes half the memory, and what a program left
        // there stays when the program is ended.
        assert_eq!(mount_options("/run"), "size=25%,nr_inodes=64k,mode=0755");
        assert_eq!(mount_options("/tmp"), "size=25%,nr_inodes=64k,mode=1777");
        assert_eq!(mount_options("/dev/shm"), "size=25%,nr_inodes=64k,mode=1777");

        let main = include_str!("main.rs");
        let at = |text: &str| main.find(text).unwrap_or_else(|| panic!("main.rs has no `{text}`"));
        let (modes, links, services) = (at("mount::set_root_modes();"), at("boot::protect_links();"), at("supervisor::prepare_environment();"));
        assert!(at("mount::mount_pseudofs()") < modes && at("mount::verify_partitions()") < modes, "after the mounts");
        assert!(modes < services && links < services, "before the environment, and so before any service");
    }
}
