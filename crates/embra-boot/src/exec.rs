//! What a program that stays, or reads another's bytes, is handed of its
//! parent's descriptors: the standard three. embrad starts every service so,
//! the model server, the swarm service with its database, and the DHCP client
//! and the Wi-Fi supplicant beside a card; the brain, the readers of a
//! document.

use std::process::Command;

/// Has every descriptor above the standard three closed at `command`'s exec,
/// whatever its own flag says. The standard library makes each descriptor so
/// already; this holds for one that was made another way too. What the
/// program is to hold besides is let through after this call (the web
/// console's doors, `embrad/src/doors.rs`). They are closed by the exec and
/// not before it: a start that fails is told through one of them.
pub fn stdio_alone(command: &mut Command) {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: the closure runs in the child between the fork and the
        // exec and makes one system call, close_range, on the child's own
        // copy of the descriptor table; it allocates nothing and takes no
        // lock.
        unsafe {
            command.pre_exec(|| {
                let (first, last): (libc::c_uint, libc::c_uint) = (3, libc::c_uint::MAX);
                if libc::syscall(libc::SYS_close_range, first, last, libc::CLOSE_RANGE_CLOEXEC) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = command;
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    /// A child is handed the standard three descriptors and no other, one
    /// that was made without the flag that closes it at an exec included; a
    /// program that is not there is still told as a failed start.
    #[test]
    fn a_child_is_handed_the_standard_three_and_no_other() {
        // SAFETY: a copy of this process's own standard input, closed below.
        let kept = unsafe { libc::dup(0) };
        assert!(kept > 2, "{kept}");
        let look = || {
            let mut command = Command::new("/bin/sh");
            command.arg("-c").arg(format!("[ -e /proc/self/fd/{kept} ]"));
            command
        };
        assert!(look().status().unwrap().success(), "dup makes one that goes through an exec");
        let mut command = look();
        stdio_alone(&mut command);
        assert!(!command.status().unwrap().success(), "the child holds descriptor {kept}");
        let mut command = Command::new("/bin/sh");
        command.arg("-c").arg("[ -e /proc/self/fd/0 ] && [ -e /proc/self/fd/1 ] && [ -e /proc/self/fd/2 ]");
        stdio_alone(&mut command);
        assert!(command.status().unwrap().success(), "the standard three");
        let mut missing = Command::new("/no/such/program");
        stdio_alone(&mut missing);
        assert_eq!(missing.status().unwrap_err().kind(), std::io::ErrorKind::NotFound);
        // SAFETY: the descriptor made above.
        unsafe { libc::close(kept) };
    }
}
