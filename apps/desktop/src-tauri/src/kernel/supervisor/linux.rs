//! Process identity uses the kernel's boot-relative start tick, never wall time.
use super::OwnedPid;
use std::io::{BufRead as _, BufReader};
use std::os::fd::{FromRawFd as _, OwnedFd};
use std::path::Path;
use zephyr_service::protocol::{LinuxCheck, LinuxProof};

pub(crate) mod tun;

/// An earlier TUN grant may still be on the file. Suppress it for this exec
/// only, so an ordinary child remains inspectable without a privileged host.
pub(crate) fn unprivileged(command: &mut std::process::Command) {
    use std::os::unix::process::CommandExt as _;
    fn restrict() -> std::io::Result<()> {
        // SAFETY: PR_SET_NO_NEW_PRIVS takes a flag and three unused zero arguments.
        if unsafe {
            libc::prctl(
                libc::PR_SET_NO_NEW_PRIVS,
                1_usize,
                0_usize,
                0_usize,
                0_usize,
            )
        } == -1
        {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }
    // SAFETY: the child only makes a prctl syscall and reads errno before exec.
    unsafe { command.pre_exec(restrict) };
}

// PR_SET_PDEATHSIG refers to the creating *thread*. A runtime worker can
// retire long before the application exits. Keep one process-wide creator
// asleep on a channel, and send only the final spawn and handle registration
// through it. Hashing, permission checks and all waits stay on the caller.
struct Launch {
    command: std::process::Command,
    extension: Option<super::Extension>,
    reservation: super::UnsentPool,
    reply: std::sync::mpsc::SyncSender<std::io::Result<super::ManagedChild>>,
}

fn creator() -> std::io::Result<std::sync::mpsc::SyncSender<Launch>> {
    let (tx, rx) = std::sync::mpsc::sync_channel::<Launch>(1);
    std::thread::Builder::new()
        .name("kernel-launch".to_owned())
        .spawn(move || {
            for request in rx {
                let child = super::Supervisor::create_child(
                    request.command,
                    request.extension,
                    request.reservation,
                );
                // Dropping an unclaimed result reaps a cancelled start.
                let _ = request.reply.send(child);
            }
        })?;
    Ok(tx)
}

pub(super) fn launch(
    command: std::process::Command,
    extension: Option<super::Extension>,
    reservation: super::UnsentPool,
) -> std::io::Result<super::ManagedChild> {
    static CREATOR: std::sync::LazyLock<std::io::Result<std::sync::mpsc::SyncSender<Launch>>> =
        std::sync::LazyLock::new(creator);
    let unavailable = || std::io::Error::other("kernel creator unavailable");
    let sender = CREATOR.as_ref().map_err(|_error| unavailable())?;
    let (reply, receive) = std::sync::mpsc::sync_channel(1);
    sender
        .send(Launch {
            command,
            extension,
            reservation,
            reply,
        })
        .map_err(|_error| unavailable())?;
    receive.recv().map_err(|_error| unavailable())?
}

fn start_tick(stat: &[u8]) -> Option<u64> {
    // Field 2 (comm) may contain spaces, parentheses and non-UTF8 bytes.
    // The first token after its final ')' is field 3 (state).
    let fields = stat.get(stat.iter().rposition(|&b| b == b')')? + 1..)?;
    std::str::from_utf8(fields)
        .ok()?
        .split_ascii_whitespace()
        .nth(19)?
        .parse()
        .ok()
}

pub(super) fn identity(pid: u32) -> Option<OwnedPid> {
    let data = std::fs::read(format!("/proc/{pid}/stat")).ok()?;
    Some(OwnedPid {
        pid,
        started_at: start_tick(&data)?,
    })
}

// /proc encodes each address word in native byte order. A dual-stack
// listener can accept our IPv4 client through an IPv4-mapped IPv6 socket.
fn loopback(mapped: bool) -> String {
    let ip = u32::from_ne_bytes(std::net::Ipv4Addr::LOCALHOST.octets());
    if mapped {
        let marker = u32::from_ne_bytes([0, 0, 255, 255]);
        format!("0000000000000000{marker:08X}{ip:08X}")
    } else {
        format!("{ip:08X}")
    }
}

fn accepted_inodes(
    pending: &mut std::collections::BTreeSet<(u16, u16)>,
    sockets: &mut std::collections::BTreeSet<u64>,
    mapped: bool,
) -> Option<()> {
    let table = if mapped {
        "/proc/self/net/tcp6"
    } else {
        "/proc/self/net/tcp"
    };
    let prefix = format!("{}:", loopback(mapped));
    let port = |field: &str| u16::from_str_radix(field.strip_prefix(&prefix)?, 16).ok();
    let mut rows = BufReader::new(std::fs::File::open(table).ok()?);
    let mut row = String::new();
    while !pending.is_empty() && rows.read_line(&mut row).ok()? != 0 {
        let mut fields = row.split_ascii_whitespace().skip(1);
        let local = fields.next();
        let remote = fields.next();
        if fields.next() == Some("01") {
            let pair = local.and_then(port).zip(remote.and_then(port));
            if pair.is_some_and(|ports| pending.remove(&ports)) {
                // Inode zero means the connection is still on the accept queue.
                let inode = fields.nth(5)?.parse::<u64>().ok()?;
                if inode == 0 || !sockets.insert(inode) {
                    return None;
                }
            }
        }
        row.clear();
    }
    Some(())
}

/// The caller holds the connected client socket across this observation.
/// Checking only the listening port would admit a different accepted peer
/// during a restart or when several listeners share the port.
pub(super) fn owns_peer(process: OwnedPid, server: u16, client: u16) -> bool {
    owns_peers(process, &[(server, client)])
}

/// All client sockets must remain open until this proof completes. Neither
/// an earlier batch nor an earlier retry can supply a missing descriptor.
pub(super) fn owns_peers(process: OwnedPid, peers: &[(u16, u16)]) -> bool {
    use std::collections::BTreeSet;
    if peers.is_empty()
        || peers.iter().any(|(server, client)| server == client)
        || identity(process.pid) != Some(process)
    {
        return false;
    }
    let mut pending = peers.iter().copied().collect::<BTreeSet<_>>();
    let mut sockets = BTreeSet::new();
    if pending.len() != peers.len() {
        return false;
    }
    for mapped in [false, true] {
        if pending.is_empty() {
            break;
        }
        if accepted_inodes(&mut pending, &mut sockets, mapped).is_none() {
            return false;
        }
    }
    if !pending.is_empty() {
        return false;
    }
    owns_sockets(process, &sockets)
}

fn owns_sockets(process: OwnedPid, sockets: &std::collections::BTreeSet<u64>) -> bool {
    if sockets.is_empty() || sockets.contains(&0) || identity(process.pid) != Some(process) {
        return false;
    }
    let mut pending = sockets.clone();
    let local = std::fs::read_dir(format!("/proc/{}/fd", process.pid)).is_ok_and(|fds| {
        fds.flatten().any(|fd| {
            let Ok(target) = std::fs::read_link(fd.path()) else {
                return false;
            };
            target
                .to_str()
                .and_then(|s| {
                    s.strip_prefix("socket:[")?
                        .strip_suffix(']')?
                        .parse::<u64>()
                        .ok()
                })
                .is_some_and(|id| pending.remove(&id) && pending.is_empty())
        })
    });
    // Never complete a partial local result with a later host observation.
    (local
        || crate::kernel::guard::inspect(
            process,
            LinuxCheck::Sockets {
                inodes: sockets.iter().copied().collect(),
            },
        ) == Some(LinuxProof::Confirmed {}))
        && identity(process.pid) == Some(process)
}

/// Re-check the image and cwd between two observations of the same process.
/// This can reject a stale record but can never confer ownership by itself.
fn matches_record(recorded: OwnedPid, exe: &Path, home: &Path) -> bool {
    let dir = format!("/proc/{}", recorded.pid);
    let expected = Some(recorded);
    identity(recorded.pid) == expected
        && std::fs::read_link(format!("{dir}/exe")).is_ok_and(|p| p == exe)
        && std::fs::read_link(format!("{dir}/cwd")).is_ok_and(|p| p == home)
        && identity(recorded.pid) == expected
}

/// Only for a supervised child. Even a process with the same executable
/// and working directory must match the exact command, including argv[0].
pub(super) fn owns_launch(owner: OwnedPid, launch: &zephyr_kernel::LaunchSpec) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let Some(home) = &launch.cwd else {
        return false;
    };
    use sha2::{Digest as _, Sha256};
    if !matches_record(owner, &launch.program, home)
        && crate::kernel::guard::inspect(
            owner,
            LinuxCheck::Launch {
                image: Sha256::digest(launch.program.as_os_str().as_bytes()).into(),
                home: Sha256::digest(home.as_os_str().as_bytes()).into(),
            },
        ) != Some(LinuxProof::Confirmed {})
    {
        return false;
    }
    let Ok(argv) = std::fs::read(format!("/proc/{}/cmdline", owner.pid)) else {
        return false;
    };
    let expected = std::iter::once(launch.program.as_os_str())
        .chain(launch.args.iter().map(std::ffi::OsString::as_os_str));
    argv.strip_suffix(&[0])
        .is_some_and(|args| args.split(|&b| b == 0).eq(expected.map(OsStrExt::as_bytes)))
        && identity(owner.pid) == Some(owner)
}

// File capabilities can clear the parent-death signal and make /proc links
// unreadable. The original absolute argv[0] may veto reuse, never prove ownership.
const MANAGED_ARGS: &[u8] = b"\0-d\0.\0-f\0";

fn managed_command(argv: &[u8], exe: &Path, image: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt as _;
    [exe, image].iter().any(|path| {
        argv.strip_prefix(path.as_os_str().as_bytes())
            .is_some_and(|args| args.starts_with(MANAGED_ARGS))
    })
}

/// The owning app may have crashed while a kernel was still using its home.
/// Do not write a new run config or remove its cache on the strength of a
/// path match. A PID found this way cannot be stopped by the supervisor.
pub(crate) fn occupied(
    exe: &Path,
    home: &Path,
    tracked: Option<OwnedPid>,
) -> std::io::Result<bool> {
    let image = exe.canonicalize()?;
    let cwd = home.canonicalize()?;
    let mut prefix =
        vec![0; exe.as_os_str().len().max(image.as_os_str().len()) + MANAGED_ARGS.len()];
    for candidate in std::fs::read_dir("/proc")?.flatten() {
        let Some(pid) = candidate
            .file_name()
            .to_str()
            .and_then(|value| value.parse::<u32>().ok())
        else {
            continue;
        };
        let path = candidate.path();
        let Some(id) = identity(pid).filter(|id| Some(*id) != tracked) else {
            continue;
        };
        let link_match = match std::fs::read_link(path.join("exe")) {
            Ok(actual) if actual != image => continue,
            Ok(_) => std::fs::read_link(path.join("cwd")).map(|actual| actual == cwd),
            Err(error) => Err(error),
        };
        let occupied = link_match.unwrap_or_else(|_link| {
            use std::io::Read as _;
            std::fs::File::open(path.join("cmdline"))
                .and_then(|mut file| file.read(&mut prefix))
                .is_ok_and(|n| {
                    prefix
                        .get(..n)
                        .is_some_and(|argv| managed_command(argv, exe, &image))
                })
        });
        if occupied && identity(pid) == Some(id) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// A pidfd lets the kernel wake the supervisor on exit without idle polling.
pub(super) fn pidfd(pid: u32) -> Option<OwnedFd> {
    // SAFETY: pidfd_open takes a numeric PID and flags, no pointers. The
    // returned descriptor is new and exclusively owned by this caller.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0_u32) };
    let raw = i32::try_from(fd).ok().filter(|&n| n >= 0)?;
    // SAFETY: the syscall above returned an open descriptor and it has no other owner.
    Some(unsafe { OwnedFd::from_raw_fd(raw) })
}

/// Wait for a hint only. The process owner still reaps through Child and
/// publishes the exit once, even when its async monitor wakes concurrently.
pub(super) fn wait_for_exit(pid: u32, timeout: std::time::Duration) {
    use std::os::fd::AsRawFd as _;

    let Some(handle) = pidfd(pid) else {
        return;
    };
    let mut descriptor = libc::pollfd {
        fd: handle.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    let millis = i32::try_from(timeout.as_millis()).unwrap_or(i32::MAX);
    // SAFETY: descriptor is one writable pollfd and handle stays open for
    // the call. EINTR and unsupported poll fall back to bounded try_wait.
    unsafe { libc::poll(&raw mut descriptor, 1, millis) };
}

/// A bind conflict may be handed off only if the exact listening sockets
/// belong to the child we are about to retire. Never connect to the port or
/// infer ownership from the address in the previous configuration.
pub(super) fn owns_listeners(
    process: OwnedPid,
    conflicts: &std::collections::BTreeSet<(std::net::SocketAddr, zephyr_kernel::NativeTransport)>,
) -> bool {
    use std::collections::BTreeSet;
    use std::fmt::Write as _;
    use zephyr_kernel::NativeTransport;
    if identity(process.pid) != Some(process) {
        return false;
    }
    let mut sockets = BTreeSet::new();
    for (transport, v6, name) in [
        (NativeTransport::Tcp, false, "tcp"),
        (NativeTransport::Tcp, true, "tcp6"),
        (NativeTransport::Udp, false, "udp"),
        (NativeTransport::Udp, true, "udp6"),
    ] {
        let mut expected = BTreeSet::new();
        for (address, protocol) in conflicts {
            if address.is_ipv6() != v6 || *protocol != transport {
                continue;
            }
            let mut key = String::new();
            match address.ip() {
                std::net::IpAddr::V4(ip) => {
                    let _ = write!(key, "{:08X}", u32::from_ne_bytes(ip.octets()));
                }
                std::net::IpAddr::V6(ip) => {
                    for word in ip.octets().as_chunks::<4>().0 {
                        let _ = write!(key, "{:08X}", u32::from_ne_bytes(*word));
                    }
                }
            }
            let _ = write!(key, ":{:04X}", address.port());
            expected.insert(key);
        }
        if expected.is_empty() {
            continue;
        }
        let Ok(file) = std::fs::File::open(format!("/proc/self/net/{name}")) else {
            return false;
        };
        let mut found = BTreeSet::new();
        for entry in BufReader::new(file).lines().skip(1) {
            let Ok(line) = entry else { return false };
            let mut fields = line.split_ascii_whitespace().skip(1);
            let Some(local) = fields.next() else {
                return false;
            };
            if !expected.contains(local) {
                continue;
            }
            let state = fields.nth(1);
            if transport == NativeTransport::Tcp && state != Some("0A") {
                continue;
            }
            let Some(inode) = fields.nth(5).and_then(|s| s.parse::<u64>().ok()) else {
                return false;
            };
            sockets.insert(inode);
            found.insert(local.to_owned());
        }
        if expected != found {
            return false;
        }
    }
    owns_sockets(process, &sockets)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ordinary_exec_cannot_acquire_file_capabilities() -> std::io::Result<()> {
        let mut command = std::process::Command::new("/bin/cat");
        command.arg("/proc/self/status");
        unprivileged(&mut command);
        let status = command.output()?;
        assert!(status.status.success());
        assert!(String::from_utf8_lossy(&status.stdout)
            .lines()
            .any(|line| line == "NoNewPrivs:\t1"));
        Ok(())
    }

    #[test]
    fn unreadable_links_only_veto_the_managed_launch() {
        let exe = Path::new("/home/user/core/mihomo");
        let image = Path::new("/data/core/mihomo");
        let veto = |argv: &[u8]| managed_command(argv, exe, image);
        assert!(veto(
            b"/home/user/core/mihomo\0-d\0.\0-f\0run_config.yaml\0"
        ));
        assert!(veto(b"/data/core/mihomo\0-d\0.\0-f\0recovery.yaml\0"));
        assert!(!veto(b"/other/mihomo\0-d\0.\0-f\0run_config.yaml\0"));
        assert!(!veto(b"/data/core/mihomo\0-d\0.\0-t\0-f\0check.yaml\0"));
    }
    #[test]
    fn only_the_accepted_socket_of_the_recorded_process_counts(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use std::net::{Ipv4Addr, TcpListener, TcpStream};
        let owner = identity(std::process::id()).ok_or("no process identity")?;
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let server = listener.local_addr()?.port();
        let connection = TcpStream::connect(listener.local_addr()?)?;
        let client = connection.local_addr()?.port();
        assert!(!owns_peer(owner, server, client));
        let (accepted, _) = listener.accept()?;
        assert!(owns_peer(owner, server, client));
        assert!(!owns_peer(
            OwnedPid {
                started_at: owner.started_at + 1,
                ..owner
            },
            server,
            client
        ));
        assert!(!owns_peer(owner, server, server));
        drop(accepted);
        assert!(!owns_peer(owner, server, client));
        Ok(())
    }

    #[test]
    fn batch_requires_every_accepted_peer_in_the_same_process() -> std::io::Result<()> {
        use std::net::{Ipv4Addr, TcpListener, TcpStream};
        let owner = identity(std::process::id()).unwrap();
        let first = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let second = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let a = TcpStream::connect(first.local_addr()?)?;
        let b = TcpStream::connect(second.local_addr()?)?;
        let pair_a = (first.local_addr()?.port(), a.local_addr()?.port());
        let pair_b = (second.local_addr()?.port(), b.local_addr()?.port());
        let peers = [pair_a, pair_b];
        let (_first, _) = first.accept()?;
        assert!(!owns_peers(owner, &peers));
        let (accepted, _) = second.accept()?;
        assert!(owns_peers(owner, &peers));
        assert!(!owns_peers(owner, &[]));
        assert!(!owns_peers(owner, &[pair_a, pair_a]));
        assert!(!owns_peers(owner, &[pair_a, (pair_b.0, 0)]));
        assert!(!owns_peers(
            OwnedPid {
                started_at: owner.started_at + 1,
                ..owner
            },
            &peers
        ));
        let mut foreign = std::process::Command::new("/bin/cat")
            .stdin(std::process::Stdio::piped())
            .spawn()?;
        let other = identity(foreign.id());
        let claimed = other.is_some_and(|pid| owns_peers(pid, &peers));
        foreign.wait()?;
        assert!(other.is_some() && !claimed);
        drop(accepted);
        assert!(!owns_peers(owner, &peers));
        Ok(())
    }

    #[test]
    fn batch_can_span_ipv4_and_mapped_loopback() -> std::io::Result<()> {
        use std::net::{Ipv4Addr, TcpListener, TcpStream};
        let owner = identity(std::process::id()).unwrap();
        let ip = Ipv4Addr::LOCALHOST;
        let v4 = TcpListener::bind((ip, 0))?;
        let mapped = TcpListener::bind((ip.to_ipv6_mapped(), 0))?;
        let a = TcpStream::connect(v4.local_addr()?)?;
        let b = TcpStream::connect((ip, mapped.local_addr()?.port()))?;
        let (_v4, _) = v4.accept()?;
        let (_mapped, _) = mapped.accept()?;
        let peers = [
            (v4.local_addr()?.port(), a.local_addr()?.port()),
            (mapped.local_addr()?.port(), b.local_addr()?.port()),
        ];
        assert!(owns_peers(owner, &peers));
        Ok(())
    }

    #[test]
    fn stat_comm_can_contain_closing_parentheses_and_spaces() {
        assert_eq!(
            start_tick(b"45 (a ) b\xff) S 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20 21 993 23"),
            Some(993)
        );
        assert_eq!(start_tick(b"45 (broken) S 4"), None);
    }
    #[test]
    fn mismatched_start_tick_directory_and_image_are_rejected(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let pid = std::process::id();
        let observed = identity(pid).ok_or("no process identity")?;
        let exe = std::env::current_exe()?;
        let home = std::env::current_dir()?.canonicalize()?;
        assert!(matches_record(observed, &exe, &home));
        assert!(occupied(&exe, &home, None)?);
        assert!(!matches_record(
            OwnedPid {
                pid,
                started_at: observed.started_at + 1
            },
            &exe,
            &home
        ));
        let foreign = home.join(exe.file_name().ok_or("no test executable name")?);
        assert!(!matches_record(observed, &foreign, &home));
        assert!(!matches_record(observed, &exe, &home.join("other")));
        Ok(())
    }
}
