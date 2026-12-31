//! Root-owned pkexec helper. EOF releases the pipe, never the firewall.
use sha2::{Digest as _, Sha256};
use std::{
    env, fs,
    io::{self, Read as _, Write as _},
    os::unix::fs::MetadataExt as _,
    path::Path,
    process::{Command, Stdio},
};
use zephyr_service::protocol::{self, LinuxCheck, LinuxGuard, LinuxProof, LINUX_PROTOCOL_VERSION};

const GROUP: &str = "/sys/fs/cgroup/zephyr_tun";
const TABLE: &str = "zephyr_disconnect";
const OWNER: &str = "zephyr:disconnect:v11";

fn denied() -> io::Error {
    io::ErrorKind::PermissionDenied.into()
}

fn nft(args: &[&str], input: &str) -> io::Result<String> {
    let mut cmd = Command::new("/usr/sbin/nft")
        .env_clear()
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(if cfg!(test) {
            Stdio::inherit()
        } else {
            Stdio::null()
        })
        .spawn()?;
    let sent = cmd
        .stdin
        .take()
        .ok_or_else(denied)?
        .write_all(input.as_bytes());
    let output = cmd.wait_with_output()?;
    sent?;
    if !output.status.success() {
        return Err(denied());
    }
    String::from_utf8(output.stdout).map_err(io::Error::other)
}

fn readback() -> io::Result<Option<String>> {
    let tables = nft(&["list", "tables"], "")?;
    if !tables
        .lines()
        .any(|line| line == format!("table inet {TABLE}"))
    {
        return Ok(None);
    }
    let text = nft(&["-nn", "-s", "list", "table", "inet", TABLE], "")?;
    if !text
        .lines()
        .any(|line| line.trim() == format!("comment \"{OWNER}\""))
    {
        return Err(denied());
    }
    Ok(Some(text))
}

fn rules(exists: bool, index: Option<u32>) -> String {
    // T1 renewals use the server's unicast address. Port 68 alone is not
    // proof of privilege; keep broadcast rebinding for non-root clients.
    let delete = if exists {
        format!("delete table inet {TABLE}\n")
    } else {
        String::new()
    };
    let tun = index.map_or_else(String::new, |id| {
        format!("meta oif {id} accept\n  socket cgroupv2 level 1 \"zephyr_tun\" accept\n")
    });
    format!("{delete}table inet {TABLE} {{
 comment \"{OWNER}\"
 chain outbound {{
  type filter hook output priority 100; policy drop;
  oifname \"lo\" accept
  {tun}ip6 hoplimit 255 icmpv6 type {{ nd-router-solicit, nd-neighbor-solicit, nd-neighbor-advert }} accept
  ip daddr 255.255.255.255 udp sport 68 udp dport 67 accept
  meta nfproto ipv4 meta skuid 0 udp sport 68 udp dport 67 accept
  ip6 daddr ff02::1:2 udp sport 546 udp dport 547 accept
 }}
}}\n")
}

fn install(index: Option<u32>) -> io::Result<String> {
    // Deletion and replacement are one netlink batch. Do not use `flush
    // ruleset`, an established-flow exception, or an interface-name wildcard.
    nft(&["-f", "-"], &rules(readback()?.is_some(), index))?;
    let text = readback()?.ok_or_else(denied)?;
    if !text.contains("hook output")
        || !text.contains("policy drop;")
        || text.contains("socket cgroupv2") != index.is_some()
    {
        return Err(denied());
    }
    Ok(text)
}

fn identity(dir: &Path, uid: u32, birth: u64) -> io::Result<()> {
    let stat = fs::read_to_string(dir.join("stat"))?;
    let tick = stat
        .rsplit_once(')')
        .and_then(|(_, tail)| tail.split_ascii_whitespace().nth(19))
        .and_then(|s| s.parse::<u64>().ok());
    let status = fs::read_to_string(dir.join("status"))?;
    let same_user = status
        .lines()
        .find_map(|s| s.strip_prefix("Uid:"))
        .is_some_and(|ids| {
            ids.split_ascii_whitespace()
                .map(str::parse::<u32>)
                .eq(std::iter::repeat_n(Ok(uid), 4))
        });
    if tick != Some(birth)
        || !same_user
        || fs::metadata(dir.join("ns/net"))?.ino() != fs::metadata("/proc/self/ns/net")?.ino()
    {
        return Err(denied());
    }
    Ok(())
}

fn tunnel(dir: &Path) -> io::Result<(String, u32)> {
    let mut found: Option<(String, u32)> = None;
    for file in fs::read_dir(dir.join("fd"))? {
        let entry = file?;
        if fs::read_link(entry.path()).ok().as_deref() != Some(Path::new("/dev/net/tun")) {
            continue;
        }
        let info = fs::read_to_string(dir.join("fdinfo").join(entry.file_name()))?;
        let name = info
            .lines()
            .find_map(|s| s.strip_prefix("iff:"))
            .ok_or_else(denied)?
            .trim();
        if name.is_empty()
            || !name
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
        {
            return Err(denied());
        }
        let id = fs::read_to_string(Path::new("/sys/class/net").join(name).join("ifindex"))?
            .trim()
            .parse::<u32>()
            .map_err(|_parse| denied())?;
        if id <= 1
            || found
                .as_ref()
                .is_some_and(|(old, index)| old != name || *index != id)
        {
            return Err(denied());
        }
        found = Some((name.to_owned(), id));
    }
    found.ok_or_else(denied)
}

fn parent(dir: &Path) -> io::Result<u32> {
    fs::read_to_string(dir.join("status"))?
        .lines()
        .find_map(|s| s.strip_prefix("PPid:")?.trim().parse::<u32>().ok())
        .filter(|pid| *pid > 1)
        .ok_or_else(denied)
}

// File capabilities can make /proc links unreadable by the desktop. Check
// only its own direct children. No caller path is ever opened, no descriptor
// list is returned, and a failed observation cannot change packet policy.
fn inspect(
    uid: u32,
    desktop: u32,
    pid: u32,
    birth: u64,
    query: &LinuxCheck,
) -> io::Result<LinuxProof> {
    use std::{collections::BTreeSet, os::unix::ffi::OsStrExt as _};
    let dir = Path::new("/proc").join(pid.to_string());
    let current = || {
        identity(&dir, uid, birth)?;
        if parent(&dir)? != desktop || parent(Path::new("/proc/self"))? != desktop {
            return Err(denied());
        }
        Ok(())
    };
    current()?;
    let proof = match query {
        LinuxCheck::Sockets { inodes } => {
            let mut pending: BTreeSet<_> =
                inodes.iter().map(|id| format!("socket:[{id}]")).collect();
            if pending.is_empty() || pending.len() != inodes.len() || inodes.contains(&0) {
                return Err(denied());
            }
            for fd in fs::read_dir(dir.join("fd"))? {
                if let Ok(link) = fs::read_link(fd?.path()) {
                    if let Some(name) = link.to_str() {
                        pending.remove(name);
                    }
                }
                if pending.is_empty() {
                    break;
                }
            }
            if !pending.is_empty() {
                return Err(denied());
            }
            LinuxProof::Confirmed {}
        }
        LinuxCheck::Launch { image, home } => {
            for (link, expected) in [("exe", image), ("cwd", home)] {
                let path = fs::read_link(dir.join(link))?;
                let hash: [u8; 32] = Sha256::digest(path.as_os_str().as_bytes()).into();
                if &hash != expected {
                    return Err(denied());
                }
            }
            LinuxProof::Confirmed {}
        }
        LinuxCheck::Tunnel { namespace } => {
            let local = fs::metadata("/proc/self/ns/net")?;
            if (local.dev(), local.ino()) != *namespace {
                return Err(denied());
            }
            let (name, index) = tunnel(&dir)?;
            LinuxProof::Tunnel { name, index }
        }
    };
    current()?;
    Ok(proof)
}

fn attach(uid: u32, pid: u32, birth: u64) -> io::Result<String> {
    let dir = Path::new("/proc").join(pid.to_string());
    identity(&dir, uid, birth)?;
    let image = fs::File::open(dir.join("exe"))?;
    let mut digest = Sha256::new();
    let mut input = (&image).take(268_435_457);
    let mut buffer = [0; 8192];
    loop {
        let count = input.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        digest.update(buffer.get(..count).ok_or_else(denied)?);
    }
    zephyr_kernel::Mihomo::installed_plan(&hex::encode(digest.finalize()))
        .map_err(|_pin| denied())?;
    let device = tunnel(&dir)?;
    let procs = Path::new(GROUP).join("cgroup.procs");
    if fs::read_to_string(&procs)?
        .lines()
        .any(|s| s.parse() != Ok(pid))
    {
        return Err(denied());
    }
    identity(&dir, uid, birth)?;
    fs::write(procs, pid.to_string())?;
    identity(&dir, uid, birth)?;
    if tunnel(&dir)? != device || image.metadata()?.ino() != fs::metadata(dir.join("exe"))?.ino() {
        return Err(denied());
    }
    install(Some(device.1))
}

fn release() -> io::Result<()> {
    if readback()?.is_some() {
        nft(&["delete", "table", "inet", TABLE], "")?;
    }
    if readback()?.is_some() {
        return Err(denied());
    }
    Ok(())
}

const LOCK: &str = "/run/zephyr-disconnect.lock";

#[derive(Default)]
struct Lease {
    attached: bool,
    group: Option<u64>,
}

impl Lease {
    fn claim_group(&mut self) -> io::Result<()> {
        let create = !Path::new(GROUP).try_exists()?;
        if create {
            fs::create_dir(GROUP)?;
        }
        let group = fs::symlink_metadata(GROUP)?;
        if !group.is_dir() || group.uid() != 0 || group.mode() & 0o022 != 0 {
            return Err(denied());
        }
        // Only reclaim the cgroup created by this helper in the same boot.
        let id = group.ino().to_string();
        if create {
            fs::write(LOCK, &id)?;
        } else if fs::read_to_string(LOCK)? != id {
            return Err(denied());
        }
        self.group = Some(group.ino());
        Ok(())
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        // A GUI crash must revoke the old device exception, not the block.
        if self.attached {
            let _closed = install(None);
        }
        if let Some(id) = self.group {
            if fs::symlink_metadata(GROUP).is_ok_and(|meta| meta.ino() == id) {
                let _empty = fs::remove_dir(GROUP);
            }
        }
    }
}

pub(super) fn serve() -> io::Result<()> {
    let uid = env::var("PKEXEC_UID")
        .ok()
        .and_then(|s| s.parse::<u32>().ok())
        .ok_or_else(denied)?;
    if !env::args()
        .skip(1)
        .eq(["guard", &LINUX_PROTOCOL_VERSION.to_string()])
    {
        return Err(denied());
    }
    let mut reader = io::stdin().lock();
    let mut expected = None;
    let lock = fs::File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(LOCK)?;
    let desktop = parent(Path::new("/proc/self"))?;
    io::stdout().write_all(&protocol::encode(&LINUX_PROTOCOL_VERSION)?)?;
    io::stdout().flush()?;
    let mut lease = Lease::default();
    while let Some(frame) = protocol::read_frame(&mut reader).map_err(io::Error::other)? {
        let action: LinuxGuard = serde_json::from_slice(&frame)?;
        if expected.is_none() && matches!(action, LinuxGuard::Arm {} | LinuxGuard::Release {}) {
            lock.try_lock().map_err(io::Error::other)?;
        }
        expected = match &action {
            LinuxGuard::Inspect {
                pid,
                started_at,
                query,
            } => {
                let proof = inspect(uid, desktop, *pid, *started_at, query)
                    .unwrap_or(LinuxProof::Unconfirmed {});
                io::stdout().write_all(&protocol::encode(&proof)?)?;
                io::stdout().flush()?;
                continue;
            }
            LinuxGuard::Arm {} => {
                lease.claim_group()?;
                Some(install(None)?)
            }
            LinuxGuard::Attach { pid, started_at } if expected.is_some() => {
                lease.attached = true;
                Some(attach(uid, *pid, *started_at)?)
            }
            LinuxGuard::Verify {} if expected.is_some() && readback()? == expected => expected,
            LinuxGuard::Release {} => {
                release()?;
                lease.attached = false;
                if lease.group.is_none() && Path::new(GROUP).try_exists()? {
                    let _owned = lease.claim_group();
                }
                lease = Lease::default();
                lock.unlock()?;
                None
            }
            LinuxGuard::Verify {} | LinuxGuard::Attach { .. } => return Err(denied()),
        };
        io::stdout().write_all(&protocol::encode(&action)?)?;
        io::stdout().flush()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inspect_requires_current_caller_and_all_open_sockets() -> io::Result<()> {
        use std::os::{fd::AsRawFd as _, unix::ffi::OsStrExt as _};
        let this = Path::new("/proc/self");
        let desktop = parent(this)?;
        let uid = fs::metadata(this)?.uid();
        let pid = std::process::id();
        let tick = fs::read_to_string(this.join("stat"))?
            .rsplit_once(')')
            .ok_or_else(denied)?
            .1
            .split_ascii_whitespace()
            .nth(19)
            .ok_or_else(denied)?
            .parse::<u64>()
            .map_err(io::Error::other)?;
        let listener = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))?;
        let inode = fs::metadata(this.join("fd").join(listener.as_raw_fd().to_string()))?.ino();
        let query = LinuxCheck::Sockets {
            inodes: vec![inode],
        };
        let prove = |query: &LinuxCheck| inspect(uid, desktop, pid, tick, query);
        assert_eq!(prove(&query)?, LinuxProof::Confirmed {});
        assert!(inspect(uid ^ 1, desktop, pid, tick, &query).is_err());
        assert!(inspect(uid, desktop ^ 1, pid, tick, &query).is_err());
        assert!(inspect(uid, desktop, pid, tick + 1, &query).is_err());
        for inodes in [
            vec![],
            vec![inode, inode],
            vec![inode, 0],
            vec![inode, u64::MAX],
        ] {
            assert!(prove(&LinuxCheck::Sockets { inodes }).is_err());
        }
        let image = Sha256::digest(env::current_exe()?.as_os_str().as_bytes()).into();
        let home = Sha256::digest(env::current_dir()?.as_os_str().as_bytes()).into();
        assert_eq!(
            prove(&LinuxCheck::Launch { image, home })?,
            LinuxProof::Confirmed {}
        );
        assert!(prove(&LinuxCheck::Launch {
            image,
            home: [0; 32]
        })
        .is_err());
        drop(listener);
        assert!(prove(&query).is_err());
        Ok(())
    }
    #[test]
    fn atomic_dual_stack_policy_has_no_fallback_to_user_or_established_flows() {
        let active = rules(true, Some(42));
        assert!(
            active.starts_with("delete table inet zephyr_disconnect\ntable inet zephyr_disconnect")
        );
        assert!(active.contains("policy drop;") && active.contains("meta oif 42 accept"));
        assert!(active.contains("socket cgroupv2"));
        assert!(!active.contains("established") && !active.contains("flush"));
        let closed = rules(false, None);
        for policy in [&active, &closed] {
            assert!(policy.contains("ip daddr 255.255.255.255 udp sport 68 udp dport 67 accept"));
            assert!(
                policy.contains("meta nfproto ipv4 meta skuid 0 udp sport 68 udp dport 67 accept")
            );
            assert_eq!(policy.matches("skuid").count(), 1);
            assert_eq!(policy.matches("udp sport 68").count(), 2);
        }
        assert!(
            !closed.contains("meta oif")
                && !closed.contains("delete")
                && !closed.contains("cgroupv2")
        );
        assert!(closed.contains("oifname \"lo\" accept"));
    }
    #[test]
    fn wire_cannot_select_rules() {
        for text in [
            r#"{"type":"arm","rule":"accept"}"#,
            r#"{"type":"attach","index":2}"#,
        ] {
            assert!(serde_json::from_str::<LinuxGuard>(text).is_err());
        }
    }

    // In a disposable VM with an empty /sys/fs/cgroup/zephyr_tun, unshare
    // the network and mount namespaces and remount sysfs before running.
    #[test]
    #[ignore = "needs a private network namespace, cgroup v2 and CAP_NET_ADMIN"]
    fn isolated_netns() -> io::Result<()> {
        use std::net::UdpSocket;
        assert_ne!(
            fs::read_link("/proc/self/ns/net")?,
            fs::read_link("/proc/1/ns/net")?
        );
        assert_eq!(fs::read_to_string("/proc/self/cgroup")?.trim(), "0::/");
        assert!(readback()?.is_none());
        assert!(fs::read_to_string(Path::new(GROUP).join("cgroup.procs"))?.is_empty());
        let ip = |args: &str| -> io::Result<()> {
            assert!(Command::new("/usr/bin/ip")
                .args(args.split_whitespace())
                .status()?
                .success());
            Ok(())
        };
        let link = || -> io::Result<u32> {
            ip("link add wan type dummy")?;
            ip("link set wan up")?;
            ip("address add 192.0.2.1/24 dev wan")?;
            ip("-6 address add 2001:db8::1/64 dev wan nodad")?;
            fs::read_to_string("/sys/class/net/wan/ifindex")?
                .trim()
                .parse()
                .map_err(io::Error::other)
        };
        ip("link set lo up")?;
        let id = link()?;
        let v4 = UdpSocket::bind("0.0.0.0:0")?;
        let v6 = UdpSocket::bind("[::]:0")?;
        let send = |allow: bool| {
            for result in [
                v4.send_to(b"a", "192.0.2.2:53"),
                v6.send_to(b"b", "[2001:db8::2]:3478"),
            ] {
                if allow {
                    assert_eq!(result.ok(), Some(1));
                } else {
                    assert_eq!(
                        result.err().map(|e| e.kind()),
                        Some(io::ErrorKind::PermissionDenied)
                    );
                }
            }
        };
        send(true);
        nft(&["add", "table", "inet", "unrelated"], "")?;
        let closed = install(None)?;
        send(false);
        let local = UdpSocket::bind("127.0.0.1:0")?;
        local.set_read_timeout(Some(std::time::Duration::from_secs(1)))?;
        local.send_to(b"x", local.local_addr()?)?;
        assert_eq!(local.recv(&mut [0])?, 1);
        install(Some(id))?;
        send(true);
        ip("link del wan")?;
        let replacement = link()?;
        assert_ne!(replacement, id);
        send(false);
        install(Some(replacement))?;
        send(true);
        install(None)?;
        send(false);
        install(Some(id))?;
        send(false);
        let pid = std::process::id().to_string();
        fs::write(Path::new(GROUP).join("cgroup.procs"), &pid)?;
        let core = UdpSocket::bind("0.0.0.0:0")?;
        assert_eq!(core.send_to(b"x", "192.0.2.2:53")?, 1);
        send(false);
        fs::write("/sys/fs/cgroup/cgroup.procs", pid)?;
        drop(Lease {
            attached: true,
            group: None,
        });
        assert_eq!(
            core.send_to(b"x", "192.0.2.2:53").err().map(|e| e.kind()),
            Some(io::ErrorKind::PermissionDenied)
        );
        assert_eq!(install(None)?, closed);
        release()?;
        release()?;
        send(true);
        assert!(nft(&["list", "tables"], "")?.contains("unrelated"));
        nft(&["add", "table", "inet", TABLE], "")?;
        assert!(release().is_err());
        Ok(())
    }
}
