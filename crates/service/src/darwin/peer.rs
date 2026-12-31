//! Credentials are obtained from the connected socket, never the wire.
use super::{
    ClientError, Connection, ErrorCode, FrameError, Process, Session, StartCore, VerifiedInputs,
};
use std::{
    mem::{size_of, MaybeUninit},
    os::{fd::AsRawFd as _, unix::net::UnixStream},
};

pub(super) fn device_index(name: &str) -> Option<u32> {
    let interface = std::ffi::CString::new(name).ok()?;
    // SAFETY: terminated interface name remains valid during lookup.
    let index = unsafe { libc::if_nametoindex(interface.as_ptr()) };
    (index != 0).then_some(index)
}

/// Kernel process start time in microseconds and effective user ID.
#[must_use]
pub fn identity(pid: u32) -> Option<(u64, u32)> {
    lookup(pid).ok()
}

/// Permission loss and incomplete observations cannot certify an exit.
pub fn root_exited(pid: u32, started: u64) -> std::io::Result<bool> {
    match lookup(pid) {
        Ok((current, _)) if current != started => Ok(true),
        Ok((_, 0)) => Ok(false),
        Ok(_) => Err(std::io::ErrorKind::PermissionDenied.into()),
        Err(err) if err.raw_os_error() == Some(libc::ESRCH) => Ok(true),
        Err(err) => Err(err),
    }
}

fn lookup(pid: u32) -> std::io::Result<(u64, u32)> {
    use std::io::ErrorKind::{InvalidData, InvalidInput};
    if pid <= 1 {
        return Err(InvalidInput.into());
    }
    let target = i32::try_from(pid).map_err(|_range| InvalidInput)?;
    let size = i32::try_from(size_of::<libc::proc_bsdinfo>()).map_err(|_range| InvalidData)?;
    let mut info = MaybeUninit::<libc::proc_bsdinfo>::uninit();
    // SAFETY: the output buffer is sized for PROC_PIDTBSDINFO.
    let count = unsafe {
        libc::proc_pidinfo(
            target,
            libc::PROC_PIDTBSDINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    if count <= 0 {
        return Err(std::io::Error::last_os_error());
    }
    if count != size {
        return Err(InvalidData.into());
    }
    // SAFETY: the kernel reported a complete structure.
    let data = unsafe { info.assume_init() };
    let started = data
        .pbi_start_tvsec
        .checked_mul(1_000_000)
        .and_then(|s| s.checked_add(data.pbi_start_tvusec))
        .ok_or(InvalidData)?;
    (data.pbi_pid == pid && started != 0)
        .then_some((started, data.pbi_uid))
        .ok_or_else(|| InvalidData.into())
}

fn user(stream: &UnixStream) -> Option<u32> {
    let mut uid = 0;
    let mut gid = 0;
    // SAFETY: the connected descriptor remains borrowed and both outputs are valid.
    let rc = unsafe { libc::getpeereid(stream.as_raw_fd(), &mut uid, &mut gid) };
    (rc == 0).then_some(uid)
}

fn client_pid(stream: &UnixStream) -> Option<u32> {
    let mut pid: libc::pid_t = 0;
    let size = libc::socklen_t::try_from(size_of::<libc::pid_t>()).ok()?;
    let mut len = size;
    // SAFETY: LOCAL_PEERPID writes one pid_t and reports the length through len.
    let rc = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_LOCAL,
            libc::LOCAL_PEERPID,
            std::ptr::addr_of_mut!(pid).cast(),
            &mut len,
        )
    };
    if rc != 0 || len != size {
        return None;
    }
    u32::try_from(pid).ok()
}

/// The user-authorized helper receives these three numbers at bootstrap,
/// independently of all socket traffic. No grant survives desktop restart.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Desktop {
    pub(super) uid: u32,
    pub(super) pid: u32,
    pub(super) started: u64,
}

pub(super) fn elevated() -> bool {
    // SAFETY: geteuid takes no arguments and cannot fail.
    unsafe { libc::geteuid() == 0 }
}

impl Desktop {
    #[must_use]
    pub fn verified(uid: u32, pid: u32, started: u64) -> Option<Self> {
        let owner = Self { uid, pid, started };
        owner.current().then_some(owner)
    }

    #[must_use]
    pub fn current(self) -> bool {
        self.uid != 0 && identity(self.pid) == Some((self.started, self.uid))
    }

    pub(super) fn accepts(self, stream: &UnixStream) -> bool {
        elevated()
            && user(stream) == Some(self.uid)
            && client_pid(stream) == Some(self.pid)
            && self.current()
    }

    /// Check both the accepted peer and the exact still-live desktop before
    /// touching the session. The identity is checked again at launch.
    pub(super) fn serve<P, F>(
        self,
        stream: UnixStream,
        session: Session<P>,
        prepare: impl FnMut(&StartCore, VerifiedInputs) -> Result<F, ErrorCode>,
    ) -> Result<(), FrameError>
    where
        P: Process,
        F: FnOnce(std::fs::File) -> Result<P, ErrorCode> + Send + 'static,
    {
        if !self.accepts(&stream) {
            return Err(FrameError::Io(std::io::ErrorKind::PermissionDenied.into()));
        }
        super::serve(stream, session, self.uid, move || self.current(), prepare)
    }
}

impl Connection {
    /// No handshake or configuration bytes go to a user-owned endpoint.
    pub fn authenticate(stream: UnixStream) -> Result<Self, ClientError> {
        if user(&stream) != Some(0) {
            return Err(ClientError::UntrustedServer);
        }
        Self::handshake(stream)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desktop_permission_is_bound_to_the_current_process() -> Result<(), Box<dyn std::error::Error>>
    {
        let pid = std::process::id();
        let (start, uid) = identity(pid).ok_or("current process")?;
        assert!(root_exited(1, start).is_err());
        assert!(root_exited(pid, start + 1)?);
        if uid == 0 {
            assert!(!root_exited(pid, start)?);
        } else {
            assert!(root_exited(pid, start).is_err());
        }
        assert!(Desktop::verified(0, pid, start).is_none());
        assert!(Desktop::verified(uid, pid, start + 1).is_none());
        assert!(Desktop::verified(uid, 1, start).is_none());
        if uid != 0 {
            assert!(Desktop::verified(uid, pid, start).is_some());
            let (app, mut other) = UnixStream::pair()?;
            assert!(matches!(
                Connection::authenticate(app),
                Err(ClientError::UntrustedServer)
            ));
            let mut bytes = Vec::new();
            std::io::Read::read_to_end(&mut other, &mut bytes)?;
            assert!(bytes.is_empty());
        }
        Ok(())
    }
}
