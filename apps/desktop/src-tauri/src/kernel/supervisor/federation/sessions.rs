//! A DNS answer only covers the dial. Verify the actual helper sockets before
//! starting the idle clock and before stopping, including the accept queue.
use super::super::OwnedPid;
use super::sockets;
use std::{
    collections::BTreeSet,
    net::{Ipv4Addr, SocketAddr},
};
use zephyr_kernel::NativeTransport;

pub(super) fn idle(owner: OwnedPid, ports: &BTreeSet<u16>) -> Option<bool> {
    let listeners = ports
        .iter()
        .map(|&port| {
            (
                SocketAddr::from((Ipv4Addr::LOCALHOST, port)),
                NativeTransport::Tcp,
            )
        })
        .collect();
    if ports.is_empty() || !sockets::owns_listeners(owner, &listeners) {
        return None;
    }
    #[cfg(any(windows, target_os = "macos"))]
    {
        let quiet = sockets::idle(ports)?;
        sockets::owns_listeners(owner, &listeners).then_some(quiet)
    }
    #[cfg(target_os = "linux")]
    linux_idle(owner, ports)
}

#[cfg(target_os = "linux")]
fn linux_idle(owner: OwnedPid, ports: &BTreeSet<u16>) -> Option<bool> {
    use std::io::{BufRead as _, BufReader};
    let table = std::fs::File::open("/proc/self/net/tcp").ok()?;
    let local = format!("{:08X}", u32::from_ne_bytes(Ipv4Addr::LOCALHOST.octets()));
    let mut observed = BTreeSet::new();
    for line in BufReader::new(table).lines().skip(1) {
        let row = line.ok()?;
        let mut fields = row.split_ascii_whitespace().skip(1);
        let (address, raw) = fields.next()?.split_once(':')?;
        let port = u16::from_str_radix(raw, 16).ok()?;
        if address != local || !ports.contains(&port) {
            continue;
        }
        match fields.nth(1)? {
            "0A" => {
                let (_, pending) = fields.next()?.split_once(':')?;
                if u32::from_str_radix(pending, 16).ok()? != 0 || !observed.insert(port) {
                    return Some(false);
                }
            }
            "06" => {} // TIME_WAIT has no application endpoint.
            _ => return Some(false),
        }
    }
    (observed == *ports && sockets::identity(owner.pid) == Some(owner)).then_some(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{TcpListener, TcpStream};

    #[test]
    fn queued_and_quiet_connections_prevent_reclamation() -> Result<(), Box<dyn std::error::Error>>
    {
        #[cfg(target_os = "linux")]
        let owner = sockets::identity(std::process::id()).ok_or("identity")?;
        #[cfg(target_os = "macos")]
        let owner =
            super::super::super::macos_root::identity(std::process::id()).ok_or("identity")?;
        #[cfg(windows)]
        // SAFETY: the pseudo-handle refers to this process and is never closed.
        let owner = sockets::identity_handle(
            unsafe { windows_sys::Win32::System::Threading::GetCurrentProcess() },
            std::process::id(),
        )
        .ok_or("identity")?;
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let ports = BTreeSet::from([listener.local_addr()?.port()]);
        assert_eq!(idle(owner, &ports), Some(true));
        let client = TcpStream::connect(listener.local_addr()?)?;
        assert_eq!(idle(owner, &ports), Some(false));
        let (server, _) = listener.accept()?;
        assert_eq!(idle(owner, &ports), Some(false));
        drop((client, server, listener));
        assert_eq!(idle(owner, &ports), None);
        Ok(())
    }
}
