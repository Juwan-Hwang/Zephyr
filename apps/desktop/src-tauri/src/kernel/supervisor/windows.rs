use std::mem::size_of;
use std::os::windows::io::{AsRawHandle as _, RawHandle};
use windows_sys::Win32::{Foundation::FILETIME, System::Threading::GetProcessTimes};

pub(super) fn identity_handle(handle: RawHandle, pid: u32) -> Option<super::OwnedPid> {
    let mut created = FILETIME::default();
    let mut exited = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    // SAFETY: the caller owns a live process handle and each output has its own FILETIME.
    let ok = unsafe { GetProcessTimes(handle, &mut created, &mut exited, &mut kernel, &mut user) };
    (ok != 0).then_some(super::OwnedPid {
        pid,
        started_at: (u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime),
    })
}

pub(super) fn identity(child: &std::process::Child) -> Option<super::OwnedPid> {
    identity_handle(child.as_raw_handle(), child.id())
}

/// The supervisor holds the original Child handle across the sample and
/// checks it for exit afterwards. An established server row must name that
/// process, not just a listener at the configured port.
pub(super) fn owns_peer(owner: super::OwnedPid, server: u16, client: u16) -> bool {
    use windows_sys::Win32::{
        Foundation::{ERROR_INSUFFICIENT_BUFFER, NO_ERROR},
        NetworkManagement::IpHelper::{GetExtendedTcpTable, TCP_TABLE_OWNER_PID_CONNECTIONS},
        Networking::WinSock::AF_INET,
    };
    // The table can grow between queries. Bound retries and memory, and
    // discard the entire sample on a short or inconsistent result.
    let mut words = vec![0_u32; 4096];
    for _ in 0..3 {
        let Ok(mut size) = u32::try_from(std::mem::size_of_val(words.as_slice())) else {
            return false;
        };
        // SAFETY: the initialized DWORD array is aligned for the header and
        // rows. The input byte count is exactly its writable allocation.
        let result = unsafe {
            GetExtendedTcpTable(
                words.as_mut_ptr().cast(),
                &mut size,
                0,
                u32::from(AF_INET),
                TCP_TABLE_OWNER_PID_CONNECTIONS,
                0,
            )
        };
        match result {
            NO_ERROR => return matches_peer(&words, owner.pid, server, client),
            ERROR_INSUFFICIENT_BUFFER if size <= 16 * 1024 * 1024 => {
                words.resize((size as usize).div_ceil(size_of::<u32>()), 0);
            }
            _ => return false,
        }
    }
    false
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
