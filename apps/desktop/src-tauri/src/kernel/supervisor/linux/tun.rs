//! Sample kernel route decisions without sending DNS, STUN or application
//! traffic. This is local wake evidence, never a kill-switch attestation.
use super::{identity, OwnedPid};
use std::{
    ffi::CString,
    fmt::Write as _,
    fs,
    io::{Read as _, Write as _},
    net::IpAddr,
    os::unix::fs::MetadataExt as _,
    path::Path,
    process::{Command, Stdio},
};

#[derive(PartialEq)]
struct Device {
    name: String,
    index: u32,
    namespace: (u64, u64),
}

fn namespace(path: &str) -> Option<(u64, u64)> {
    let ns = fs::metadata(path).ok()?;
    Some((ns.dev(), ns.ino()))
}

fn device(owner: OwnedPid) -> Option<Device> {
    if identity(owner.pid) != Some(owner) {
        return None;
    }
    let directory = format!("/proc/{}", owner.pid);
    // Both if_nametoindex and the route subprocess use the calling thread's
    // network namespace. Interface names and indices are local to it.
    let local = namespace("/proc/thread-self/ns/net")?;
    let remote = namespace(&format!("{directory}/ns/net"));
    if remote.is_some_and(|ns| ns != local) {
        return None;
    }
    let (name, expected) = if let Some(name) = remote.and_then(|_| local_device(&directory)) {
        (name, None)
    } else {
        use zephyr_service::protocol::{LinuxCheck, LinuxProof};
        let LinuxProof::Tunnel { name, index } =
            crate::kernel::guard::inspect(owner, LinuxCheck::Tunnel { namespace: local })?
        else {
            return None;
        };
        (name, Some(index))
    };
    let c_name = CString::new(name.as_str()).ok()?;
    // SAFETY: c_name remains a valid NUL-terminated string during the call.
    let index = unsafe { libc::if_nametoindex(c_name.as_ptr()) };
    (index != 0 && expected.is_none_or(|id| id == index) && identity(owner.pid) == Some(owner))
        .then_some(Device {
            name,
            index,
            namespace: local,
        })
}

fn local_device(directory: &str) -> Option<String> {
    let mut found = None;
    for entry in fs::read_dir(format!("{directory}/fd")).ok()? {
        let fd = entry.ok()?;
        if !fs::read_link(fd.path()).is_ok_and(|p| p == Path::new("/dev/net/tun")) {
            continue;
        }
        let info =
            fs::read_to_string(Path::new(directory).join("fdinfo").join(fd.file_name())).ok()?;
        let name = info
            .lines()
            .find_map(|line| line.strip_prefix("iff:"))?
            .trim();
        if name.is_empty() || found.as_deref().is_some_and(|other| other != name) {
            return None;
        }
        found = Some(name.to_owned());
    }
    found
}

fn nameservers(text: &str) -> Option<Vec<IpAddr>> {
    let mut servers = Vec::new();
    for line in text.lines() {
        let mut fields = line.split(['#', ';']).next()?.split_ascii_whitespace();
        if fields.next() != Some("nameserver") {
            continue;
        }
        let address = fields.next()?.parse::<IpAddr>().ok()?;
        // A stub's upstream routing cannot be inferred from its loopback socket.
        if fields.next().is_some()
            || address.is_loopback()
            || address.is_unspecified()
            || address.is_multicast()
            || address.to_canonical() != address
            || servers.len() >= 3
        {
            return None;
        }
        servers.push(address);
    }
    (!servers.is_empty()).then_some(servers)
}

fn resolvers() -> Option<Vec<IpAddr>> {
    let mut text = String::new();
    let size = fs::File::open("/etc/resolv.conf")
        .ok()?
        .take(65537)
        .read_to_string(&mut text)
        .ok()?;
    if size > 65536 {
        return None;
    }
    nameservers(&text)
}

fn matches_routes(bytes: &[u8], device: &str, expected: &[IpAddr]) -> bool {
    let mut replies =
        serde_json::Deserializer::from_slice(bytes).into_iter::<[serde_json::Value; 1]>();
    expected.iter().all(|address| {
        let Some(Ok([route])) = replies.next() else {
            return false;
        };
        route.get("dev").and_then(serde_json::Value::as_str) == Some(device)
            && route
                .get("dst")
                .and_then(serde_json::Value::as_str)
                .and_then(|s| s.parse::<IpAddr>().ok())
                == Some(*address)
    }) && replies.next().is_none()
}

fn routes(device: &str, servers: &[IpAddr]) -> Option<()> {
    let mut batch = String::new();
    let mut expected = Vec::new();
    let samples = [
        IpAddr::from([192, 0, 2, 99]),
        IpAddr::from([0x2001, 0xdb8, 0, 0, 0, 0, 0, 0x99]),
    ];
    for (address, tcp, udp) in samples
        .into_iter()
        .map(|ip| (ip, 443, 3478))
        .chain(servers.iter().map(|&ip| (ip, 53, 53)))
    {
        for (protocol, port) in [("tcp", tcp), ("udp", udp)] {
            writeln!(batch, "route get {address} ipproto {protocol} dport {port}").ok()?;
            expected.push(address);
        }
    }
    // No resolver addresses in argv, inherited environment or diagnostics.
    let mut child = Command::new("/usr/bin/ip")
        .env_clear()
        .args(["-j", "-batch", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let written = child
        .stdin
        .take()
        .is_some_and(|mut input| input.write_all(batch.as_bytes()).is_ok());
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
    let output = child.wait_with_output().ok()?;
    (written && output.status.success() && matches_routes(&output.stdout, device, &expected))
        .then_some(())
}

pub(crate) fn sample(owner: OwnedPid) -> Option<()> {
    sample_with(owner, resolvers)
}

fn sample_with(owner: OwnedPid, read_servers: impl Fn() -> Option<Vec<IpAddr>>) -> Option<()> {
    let before = device(owner)?;
    let servers = read_servers()?;
    routes(&before.name, &servers)?;
    (read_servers()? == servers && device(owner)? == before && identity(owner.pid) == Some(owner))
        .then_some(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires bench/kernel/tun_loss.sh with the desktop test executable"]
    fn isolated_route_sample() {
        let owner = identity(std::process::id()).unwrap();
        let stage = std::env::var("ZEPHYR_TUN_STAGE").unwrap();
        let confirmed = match stage.as_str() {
            "active" | "recovered" | "repaired" => true,
            "retired" | "dns" | "ipv6" | "misrouted" | "released" => false,
            _ => panic!("unexpected fixture stage"),
        };
        assert_eq!(
            resolvers(),
            nameservers("nameserver 192.0.2.53\nnameserver 2001:db8::53")
        );
        assert_eq!(sample(owner).is_some(), confirmed, "{stage}");
        if confirmed {
            let changed = std::cell::Cell::new(false);
            assert!(sample_with(owner, || {
                if changed.replace(true) {
                    nameservers("nameserver 192.0.2.54")
                } else {
                    resolvers()
                }
            })
            .is_none());
        }
    }

    #[test]
    fn resolvers_require_all_addresses_and_reject_indirection() {
        let valid = "search example\n nameserver 192.0.2.1 ; local\nnameserver 2001:db8::1";
        assert_eq!(nameservers(valid).unwrap().len(), 2);
        for invalid in [
            "127.0.0.53",
            "::1",
            "::ffff:127.0.0.1",
            "::",
            "bad",
            "192.0.2.2 extra",
        ] {
            assert!(nameservers(&format!("{valid}\nnameserver {invalid}")).is_none());
        }
        assert!(nameservers("# nameserver 192.0.2.1").is_none());
    }

    #[test]
    fn each_lookup_requires_the_exact_address_and_owned_device() {
        let expected = [
            "192.0.2.99".parse().unwrap(),
            "2001:db8::99".parse().unwrap(),
        ];
        let v4 = r#"[{"dst":"192.0.2.99","dev":"tun"}]"#;
        let v6 = r#"[{"dst":"2001:db8::99","dev":"tun"}]"#;
        let both = format!("{v4}\n{v6}");
        assert!(matches_routes(both.as_bytes(), "tun", &expected));
        for invalid in [
            both.replace("tun", "wan"),
            format!("{v4}{v4}"),
            v6.to_owned(),
            format!("{both}[]"),
            format!("{both}!"),
        ] {
            assert!(!matches_routes(invalid.as_bytes(), "tun", &expected));
        }
    }
}
