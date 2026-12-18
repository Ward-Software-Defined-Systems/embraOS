//! The web console's two doors, held by PID 1.
//!
//! embrad opens the console's port and the swarm page's before it starts
//! any service and keeps both sockets for as long as the machine is up. The
//! web console is handed them at every start and binds nothing
//! (`embra_boot::web::CONSOLE_DOOR_FLAG`). The ports are so taken at every
//! moment, also between the end of one web console and the start of the
//! next.
//!
//! A port that was free in that moment could be bound by any program of the
//! machine, whatever its user. The display console opens its page on
//! loopback with the access token in the URL and verifies no certificate
//! there (`supervisor::kiosk_args`): the program that held the port was
//! sent the token.
//!
//! A socket that listens refuses every other bind of its port, on any
//! address and by any user, since it asks for no shared port. It is closed
//! at every exec but the web console's ([`Doors::hand_over`]), so no other
//! program of the OS accepts on it. A caller that connects while no web
//! console runs waits in the socket's queue for the next one.

use std::io;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener};
use std::os::fd::AsRawFd;

use embra_boot::web::{self, Page};

/// The two sockets. The supervisor keeps them; nothing reads from them here.
pub struct Doors {
    console: TcpListener,
    swarm: TcpListener,
}

impl Doors {
    /// The OS's: the two pages' ports.
    pub fn open() -> io::Result<Doors> {
        Doors::open_at(Page::Console.port(), Page::Swarm.port())
    }

    /// On ports of the caller's own (a test passes 0 for one the kernel
    /// picks).
    pub fn open_at(console: u16, swarm: u16) -> io::Result<Doors> {
        Ok(Doors { console: listen_on(console)?, swarm: listen_on(swarm)? })
    }

    /// The flags the web console is told its doors with: each socket's
    /// number, which is the same in the web console's process as here.
    pub fn args(&self) -> Vec<String> {
        vec![
            web::CONSOLE_DOOR_FLAG.to_string(),
            self.console.as_raw_fd().to_string(),
            web::SWARM_DOOR_FLAG.to_string(),
            self.swarm.as_raw_fd().to_string(),
        ]
    }

    /// Lets both sockets through the exec of `command`, the web console's,
    /// and of no other program: here they stay closed at an exec.
    pub fn hand_over(&self, command: &mut tokio::process::Command) {
        let doors = [self.console.as_raw_fd(), self.swarm.as_raw_fd()];
        // SAFETY: the closure runs in the child between the fork and the
        // exec, on the child's own copy of the descriptor table, and makes
        // one system call a door, fcntl, which is async-signal-safe; it
        // allocates nothing and takes no lock.
        unsafe {
            command.pre_exec(move || {
                for door in doors {
                    if libc::fcntl(door, libc::F_SETFD, 0) == -1 {
                        return Err(io::Error::last_os_error());
                    }
                }
                Ok(())
            });
        }
    }

    /// Where the two doors are: the console's, then the swarm page's.
    pub fn addresses(&self) -> io::Result<(SocketAddr, SocketAddr)> {
        Ok((self.console.local_addr()?, self.swarm.local_addr()?))
    }

    /// The console's door as the web console holds it, another handle of
    /// the one socket: a test's stand-in serves on it.
    #[cfg(test)]
    pub(crate) fn console_socket(&self) -> io::Result<TcpListener> {
        self.console.try_clone()
    }
}

/// A socket that listens on `port` at every address of both families
/// (`::`; `0.0.0.0` where the kernel has no IPv6, as the web console binds
/// where nothing is handed to it), with the queue the web console's own
/// bind had: the kernel's limit.
fn listen_on(port: u16) -> io::Result<TcpListener> {
    let listener = match TcpListener::bind(SocketAddr::from((Ipv6Addr::UNSPECIFIED, port))) {
        Err(e) if e.raw_os_error() == Some(libc::EAFNOSUPPORT) => TcpListener::bind(SocketAddr::from((Ipv4Addr::UNSPECIFIED, port)))?,
        bound => bound?,
    };
    // SAFETY: one call on this process's own socket, which listens already.
    if unsafe { libc::listen(listener.as_raw_fd(), -1) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(listener)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{IpAddr, TcpStream};

    /// Whether a descriptor is closed at an exec.
    fn closed_at_exec(fd: i32) -> bool {
        // SAFETY: a flag of this process's own descriptor is read.
        unsafe { libc::fcntl(fd, libc::F_GETFD) & libc::FD_CLOEXEC != 0 }
    }

    /// While embrad holds a door, no other socket is bound to its port: not
    /// on the loopback address the display console dials, not on every
    /// address, in neither family, and not by a socket that asks to share
    /// the address (the standard library's and tokio's binds do). A caller
    /// that connects meanwhile is not refused: it waits in the door's
    /// queue, for a web console that is not there yet. With the port free
    /// between two web consoles, the first of these binds was any
    /// program's, and the display console's URL, with the token, its.
    #[test]
    fn a_door_embrad_holds_is_bound_by_nobody_else_and_keeps_its_callers_waiting() {
        let doors = Doors::open_at(0, 0).unwrap();
        let (console, swarm) = doors.addresses().unwrap();
        assert_ne!(console.port(), swarm.port());
        for door in [console, swarm] {
            let port = door.port();
            assert_eq!(door.ip(), IpAddr::V6(Ipv6Addr::UNSPECIFIED), "both families on one port");
            // The IPv6 loopback where this host has one (a container may not).
            let v6_loopback = TcpListener::bind(SocketAddr::from((Ipv6Addr::LOCALHOST, 0))).is_ok();
            let mut addresses = vec![IpAddr::V4(Ipv4Addr::LOCALHOST), IpAddr::V4(Ipv4Addr::UNSPECIFIED), IpAddr::V6(Ipv6Addr::UNSPECIFIED)];
            addresses.extend(v6_loopback.then_some(IpAddr::V6(Ipv6Addr::LOCALHOST)));
            for address in addresses {
                let refused = TcpListener::bind(SocketAddr::from((address, port))).expect_err(&format!("{address}: bound beside embrad's door"));
                assert_eq!(refused.kind(), io::ErrorKind::AddrInUse, "{address}: {refused}");
            }
            // The display console's address, and the other family's.
            let waiting = TcpStream::connect(SocketAddr::from((Ipv4Addr::LOCALHOST, port))).expect("a caller waits at the door");
            assert_eq!(waiting.peer_addr().unwrap().port(), port);
            if v6_loopback {
                TcpStream::connect(SocketAddr::from((Ipv6Addr::LOCALHOST, port))).expect("over IPv6 too");
            }
        }
        // Closed at every exec of embrad's, until the web console's own.
        let flags = doors.args();
        assert_eq!((flags[0].as_str(), flags[2].as_str()), ("--console-door", "--swarm-door"), "the shared contract's flags");
        for number in [&flags[1], &flags[3]] {
            assert!(closed_at_exec(number.parse().unwrap()), "descriptor {number}");
        }
    }

    /// The web console's process holds both doors under the numbers its
    /// flags name, and a program started without the hand-over holds
    /// neither: the swarm service, the model server and a tool's program
    /// accept on no door. Each child looks at its own descriptors.
    #[tokio::test]
    async fn the_doors_go_through_the_web_consoles_exec_and_no_other() {
        let _children = crate::supervisor::test_support::CHILDREN.lock().await;
        let doors = Doors::open_at(0, 0).unwrap();
        let flags = doors.args();
        // Whether both numbers are sockets in the child that runs this.
        let look = format!("[ -S /proc/self/fd/{} ] && [ -S /proc/self/fd/{} ]", flags[1], flags[3]);
        let child = |handed: bool| {
            let mut command = tokio::process::Command::new("/bin/sh");
            command.arg("-c").arg(&look);
            if handed {
                doors.hand_over(&mut command);
            }
            command
        };
        assert!(child(true).status().await.unwrap().success(), "the web console holds both doors");
        assert!(!child(false).status().await.unwrap().success(), "another program holds neither");
        // embrad's own stay closed at an exec: the hand-over changed the child's alone.
        for number in [&flags[1], &flags[3]] {
            assert!(closed_at_exec(number.parse().unwrap()), "descriptor {number}");
        }
    }
}
