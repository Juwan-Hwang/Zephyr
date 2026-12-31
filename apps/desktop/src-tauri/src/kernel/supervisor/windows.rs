use std::mem::size_of;
use std::os::windows::io::{AsRawHandle as _, OwnedHandle, RawHandle};
use windows_sys::Win32::{
    Foundation::FILETIME,
    System::Threading::{GetProcessId, GetProcessTimes},
};

pub(super) fn identity_handle(handle: RawHandle, pid: u32) -> Option<super::OwnedPid> {
    // SAFETY: the caller holds the process handle for the entire query.
    if pid == 0 || unsafe { GetProcessId(handle) } != pid {
        return None;
    }
    let mut created = FILETIME::default();
    let mut exited = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    // SAFETY: the caller owns a live process handle and each output has its own FILETIME.
    let ok = unsafe { GetProcessTimes(handle, &mut created, &mut exited, &mut kernel, &mut user) };
    let started_at = (u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime);
    (ok != 0 && started_at != 0).then_some(super::OwnedPid { pid, started_at })
}

pub(super) fn identity(child: &std::process::Child) -> Option<super::OwnedPid> {
    identity_handle(child.as_raw_handle(), child.id())
}

/// The supervisor holds the original Child handle across the sample and
/// checks it for exit afterwards. An established server row must name that
/// process, not just a listener at the configured port.
pub(super) fn owns_peer(owner: super::OwnedPid, server: u16, client: u16) -> bool {
    owns_peers(owner, &[(server, client)])
}

pub(super) fn owns_peers(owner: super::OwnedPid, pairs: &[(u16, u16)]) -> bool {
    use windows_sys::Win32::{
        NetworkManagement::IpHelper::TCP_TABLE_OWNER_PID_CONNECTIONS, Networking::WinSock::AF_INET,
    };
    !pairs.is_empty()
        && table(AF_INET, Some(TCP_TABLE_OWNER_PID_CONNECTIONS)).is_some_and(|words| {
            pairs
                .iter()
                .all(|&(server, client)| matches_peer(&words, owner.pid, server, client))
        })
}

pub(super) fn idle(ports: &std::collections::BTreeSet<u16>) -> Option<bool> {
    use windows_sys::Win32::{
        NetworkManagement::IpHelper::{MIB_TCP_STATE_TIME_WAIT, TCP_TABLE_OWNER_PID_CONNECTIONS},
        Networking::WinSock::AF_INET,
    };
    let rows = table(AF_INET, Some(TCP_TABLE_OWNER_PID_CONNECTIONS))?;
    super::ip_helper::idle(&rows, ports, MIB_TCP_STATE_TIME_WAIT)
}

/// A service process may deny OpenProcess to its ordinary desktop. Match
/// the original generation without locking unrelated processes or holding
/// the registry across process queries. A failed match must not reopen it.
fn service_handle(owner: super::OwnedPid) -> std::io::Result<Option<OwnedHandle>> {
    use std::io::ErrorKind;
    let Some(supervisor) = super::SUPERVISOR.get() else {
        return Ok(None);
    };
    let entry = super::lock(&supervisor.children)
        .iter()
        .find(|child| child.service == Some(owner))
        .map(|child| child.process.clone());
    let Some(tracked) = entry else {
        return Ok(None);
    };
    let child = tracked.upgrade().ok_or(ErrorKind::NotFound)?;
    let process = child.try_lock().map_err(|_lock| ErrorKind::WouldBlock)?;
    let super::ProcessHandle::Service(service) = &process.child else {
        return Err(ErrorKind::InvalidData.into());
    };
    if process.requested
        || process.identity != Some(owner)
        || service.pid != owner.pid
        || !process.registration.as_ref().is_some_and(|reg| {
            reg.owner.role == super::ProcessRole::Primary
                && reg.owner.run.instance == service.request.instance.get()
                && reg.kind == service.request.kernel
        })
    {
        return Err(ErrorKind::InvalidData.into());
    }
    service.process.try_clone().map(Some)
}

pub(super) fn owns_listeners(
    owner: super::OwnedPid,
    required: &super::listeners::Bindings,
) -> bool {
    use std::os::windows::io::FromRawHandle as _;
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
    };
    match service_handle(owner) {
        Ok(Some(process)) => return owns_listeners_handle(&process, owner, required),
        Err(_) => return false,
        Ok(None) => (),
    }
    // SAFETY: only query and wait rights; no pointers are provided.
    let raw = unsafe {
        OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
            0,
            owner.pid,
        )
    };
    if raw.is_null() {
        return false;
    }
    // SAFETY: OpenProcess returned a new non-null process handle.
    let process = unsafe { OwnedHandle::from_raw_handle(raw) };
    owns_listeners_handle(&process, owner, required)
}

pub(super) fn owns_listeners_handle(
    process: &OwnedHandle,
    owner: super::OwnedPid,
    required: &super::listeners::Bindings,
) -> bool {
    use windows_sys::Win32::{
        Foundation::WAIT_TIMEOUT,
        NetworkManagement::IpHelper::{
            MIB_TCP6ROW_OWNER_PID, MIB_TCP6TABLE_OWNER_PID, MIB_TCP_STATE_LISTEN,
            MIB_UDP6ROW_OWNER_PID, MIB_UDP6TABLE_OWNER_PID, MIB_UDPROW_OWNER_PID,
            MIB_UDPTABLE_OWNER_PID, TCP_TABLE_OWNER_PID_LISTENER,
        },
        Networking::WinSock::{AF_INET, AF_INET6},
        System::Threading::WaitForSingleObject,
    };
    const _: () = {
        assert!(MIB_TCP_STATE_LISTEN == 2);
        assert!(size_of::<MIB_TCP6ROW_OWNER_PID>() == 56);
        assert!(size_of::<MIB_UDPROW_OWNER_PID>() == 12);
        assert!(size_of::<MIB_UDP6ROW_OWNER_PID>() == 28);
        assert!(std::mem::offset_of!(MIB_TCP6TABLE_OWNER_PID, table) == 4);
        assert!(std::mem::offset_of!(MIB_UDPTABLE_OWNER_PID, table) == 4);
        assert!(std::mem::offset_of!(MIB_UDP6TABLE_OWNER_PID, table) == 4);
    };
    // SAFETY: the owned handle stays open across all four snapshots.
    let live = || unsafe { WaitForSingleObject(process.as_raw_handle(), 0) == WAIT_TIMEOUT };
    identity_handle(process.as_raw_handle(), owner.pid) == Some(owner)
        && live()
        && super::ip_helper::verify(required, owner.pid, |protocol, v6| {
            let family = if v6 { AF_INET6 } else { AF_INET };
            table(
                family,
                (protocol == zephyr_kernel::NativeTransport::Tcp)
                    .then_some(TCP_TABLE_OWNER_PID_LISTENER),
            )
        })
        .is_some()
        && live()
}

fn table(family: u16, tcp: Option<i32>) -> Option<Vec<u32>> {
    use windows_sys::Win32::{
        Foundation::{ERROR_INSUFFICIENT_BUFFER, NO_ERROR},
        NetworkManagement::IpHelper::{
            GetExtendedTcpTable, GetExtendedUdpTable, UDP_TABLE_OWNER_PID,
        },
    };
    // The table can grow between queries. Bound retries and memory, and
    // discard the entire sample on a short or inconsistent result.
    let mut words = vec![0_u32; 4096];
    for _ in 0..3 {
        let mut size = u32::try_from(std::mem::size_of_val(words.as_slice())).ok()?;
        // SAFETY: the initialized DWORD array is aligned for the header and
        // rows. The input byte count is exactly its writable allocation.
        let result = unsafe {
            let buffer = words.as_mut_ptr().cast();
            match tcp {
                Some(class) => {
                    GetExtendedTcpTable(buffer, &mut size, 0, u32::from(family), class, 0)
                }
                None => GetExtendedUdpTable(
                    buffer,
                    &mut size,
                    0,
                    u32::from(family),
                    UDP_TABLE_OWNER_PID,
                    0,
                ),
            }
        };
        match result {
            NO_ERROR if size as usize <= std::mem::size_of_val(words.as_slice()) => {
                words.truncate(size as usize / size_of::<u32>());
                return Some(words);
            }
            ERROR_INSUFFICIENT_BUFFER if size <= 16 * 1024 * 1024 => {
                words.resize((size as usize).div_ceil(size_of::<u32>()), 0);
            }
            _ => return None,
        }
    }
    None
}

fn matches_peer(table: &[u32], pid: u32, server: u16, client: u16) -> bool {
    use windows_sys::Win32::NetworkManagement::IpHelper::{
        MIB_TCPROW_OWNER_PID, MIB_TCPTABLE_OWNER_PID, MIB_TCP_STATE_ESTAB,
    };
    const ROW: usize = 6;
    const _: () = assert!(std::mem::offset_of!(MIB_TCPTABLE_OWNER_PID, table) == size_of::<u32>());
    const _: () = assert!(size_of::<MIB_TCPROW_OWNER_PID>() == ROW * size_of::<u32>());
    let Some((&count, rows)) = table.split_first() else {
        return false;
    };
    let (entries, _) = rows.as_chunks::<ROW>();
    if count as usize > entries.len() || pid == 0 || server == 0 || client == 0 || server == client
    {
        return false;
    }
    let localhost = u32::from_ne_bytes(std::net::Ipv4Addr::LOCALHOST.octets());
    let mut found = false;
    for &[state, local, local_port, remote, remote_port, owner] in
        entries.iter().take(count as usize)
    {
        if i32::try_from(state) == Ok(MIB_TCP_STATE_ESTAB)
            && local == localhost
            && remote == localhost
            && local_port & 0xffff == u32::from(server.to_be())
            && remote_port & 0xffff == u32::from(client.to_be())
        {
            if found || owner != pid {
                return false;
            }
            found = true;
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requires_one_complete_established_server_row() {
        let ip = u32::from_ne_bytes([127, 0, 0, 1]);
        let server = u32::from(9090_u16.to_be());
        let client = u32::from(41923_u16.to_be());
        let row = [5, ip, server, ip, client, 77];
        let mut sample = vec![1];
        sample.extend(row);
        let owns = |table: &[u32]| matches_peer(table, 77, 9090, 41923);
        assert!(owns(&sample));
        assert!(!matches_peer(&sample, 77, 41923, 9090));
        assert!(!matches_peer(&sample, 78, 9090, 41923));
        assert!(!matches_peer(&sample, 77, 9090, 41924));
        assert!(!owns(&[1, 2, ip, server, ip, client, 77]));
        assert!(!owns(&[1, 5, ip, server, 0, client, 77]));
        let mut duplicate = vec![2];
        duplicate.extend(row);
        assert!(!owns(&duplicate));
        duplicate.extend(row);
        assert!(!owns(&duplicate));
    }

    #[test]
    fn identifies_the_process_holding_a_real_loopback_connection() -> std::io::Result<()> {
        use std::net::{TcpListener, TcpStream};
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let server = listener.local_addr()?;
        let stream = TcpStream::connect(server)?;
        let (_accepted, client) = listener.accept()?;
        let owner = super::super::OwnedPid {
            pid: std::process::id(),
            started_at: 1,
        };
        assert_eq!(stream.local_addr()?, client);
        assert!(owns_peer(owner, server.port(), client.port()));
        Ok(())
    }
}
