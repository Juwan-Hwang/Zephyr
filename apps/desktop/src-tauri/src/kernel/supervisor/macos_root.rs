use super::OwnedPid;
use std::mem::{size_of, MaybeUninit};

use std::path::Path;

pub(super) fn identity(pid: u32) -> Option<OwnedPid> {
    process_info(pid).map(|(id, _uid)| id)
}

pub(super) fn process_info(pid: u32) -> Option<(OwnedPid, u32)> {
    let target = i32::try_from(pid).ok()?;
    let size = i32::try_from(size_of::<libc::proc_bsdinfo>()).ok()?;
    let mut info = MaybeUninit::<libc::proc_bsdinfo>::uninit();
    // SAFETY: proc_pidinfo receives a writable buffer sized for PROC_PIDTBSDINFO.
    let count = unsafe {
        libc::proc_pidinfo(
            target,
            libc::PROC_PIDTBSDINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    if count != size {
        return None;
    }
    // SAFETY: the kernel reported that it filled the entire structure.
    let data = unsafe { info.assume_init() };
    if pid <= 1 || data.pbi_pid != pid {
        return None;
    }
    let started_at = data
        .pbi_start_tvsec
        .checked_mul(1_000_000)?
        .checked_add(data.pbi_start_tvusec)?;
    (started_at > 0).then_some((OwnedPid { pid, started_at }, data.pbi_uid))
}

/// Invoked after authorization with the privileges of the original app user.
/// This mode only returns a native process timestamp. No IPC or Tauri setup.
#[must_use]
pub fn process_timestamp(pid: u32) -> Option<u64> {
    identity(pid).map(|id| id.started_at)
}

pub(crate) fn uid() -> u32 {
    // SAFETY: getuid takes no arguments and cannot fail.
    unsafe { libc::getuid() }
}

/// The privileged launcher invokes this mode as the GUI user. No caller
/// supplies a path. Failed log setup must still drain the kernel's pipe.
pub fn filter_output() {
    use std::os::unix::fs::MetadataExt as _;
    let user = uid();
    // SAFETY: geteuid takes no arguments and cannot fail.
    let effective = unsafe { libc::geteuid() };
    if user == 0 || user != effective {
        return;
    }
    let path = super::receipt::log_path(user);
    let file = crate::core_manager::core::core_process::open_log_file_for_append(Path::new(&path))
        .ok()
        .filter(|file| {
            file.metadata()
                .is_ok_and(|m| m.uid() == user && m.mode() & 0o077 == 0 && m.nlink() == 1)
        });
    let _ = super::output::drain(std::io::stdin().lock(), file);
}

pub(super) fn image(pid: u32) -> Option<std::path::PathBuf> {
    use std::os::unix::ffi::OsStrExt as _;
    let target = i32::try_from(pid).ok()?;
    let mut data = vec![0_u8; usize::try_from(libc::PROC_PIDPATHINFO_MAXSIZE).ok()?];
    let size = u32::try_from(data.len()).ok()?;
    // SAFETY: data is a writable allocation of exactly size bytes.
    let count = unsafe { libc::proc_pidpath(target, data.as_mut_ptr().cast(), size) };
    let bytes = data.get(..usize::try_from(count).ok()?)?;
    let path = Path::new(std::ffi::OsStr::from_bytes(
        bytes.strip_suffix(&[0]).unwrap_or(bytes),
    ));
    path.is_absolute().then(|| path.to_path_buf())
}

/// A process found by enumeration can block publication, never authorize a stop.
pub(super) fn occupied(exe: &Path) -> std::io::Result<bool> {
    if recorded(exe).map_err(std::io::Error::other)?.is_some() {
        return Ok(true);
    }
    ordinary_occupied(exe)
}

fn ordinary_occupied(exe: &Path) -> std::io::Result<bool> {
    use std::io;
    // XNU bsd/sys/proc_info.h: 3 selects a TTY device, 4 the effective UID.
    // proc_listpids returns bytes, unlike proc_listallpids.
    const PROC_UID_ONLY: u32 = 4;
    let expected = exe.canonicalize()?;
    let mut pids = vec![0_i32; 65_536];
    let size = i32::try_from(std::mem::size_of_val(pids.as_slice()))
        .map_err(|_| io::ErrorKind::InvalidData)?;
    // SAFETY: the buffer is aligned for pid_t and holds exactly size bytes.
    let bytes =
        unsafe { libc::proc_listpids(PROC_UID_ONLY, uid(), pids.as_mut_ptr().cast(), size) };
    let count = usize::try_from(bytes).map_err(|_| io::ErrorKind::InvalidData)?;
    if bytes >= size || !count.is_multiple_of(size_of::<i32>()) {
        return Err(io::ErrorKind::InvalidData.into());
    }
    pids.truncate(count / size_of::<i32>());
    let own = i32::try_from(std::process::id()).map_err(|_| io::ErrorKind::InvalidData)?;
    if !pids.contains(&own) {
        return Err(io::ErrorKind::InvalidData.into());
    }
    for pid in pids {
        let id = u32::try_from(pid).map_err(|_| io::ErrorKind::InvalidData)?;
        if let Some(path) = image(id) {
            if path == expected {
                return Ok(true);
            }
            continue;
        }
        // SAFETY: signal zero tests existence only. Never target a group.
        if pid <= 1
            || unsafe { libc::kill(pid, 0) } == 0
            || io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
        {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
    }
    Ok(false)
}

/// A root-owned record binds the PID and native start time to this user's
/// privileged launch. Ignore stale PIDs. An inaccessible live process blocks
/// teardown rather than being treated as dead.
pub(crate) fn recorded(exe: &Path) -> Result<Option<OwnedPid>, String> {
    use std::io::Read as _;
    use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
    let path = super::receipt::receipt_path(uid());
    let file = match std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        result => result.map_err(|error| format!("Cannot read kernel launch record: {error}"))?,
    };
    let metadata = file.metadata().map_err(|error| error.to_string())?;
    if !metadata.is_file()
        || metadata.uid() != 0
        || metadata.mode() & 0o022 != 0
        || metadata.len() > 64
    {
        return Err("Untrusted privileged launch record".to_owned());
    }
    let mut record = String::new();
    file.take(65)
        .read_to_string(&mut record)
        .map_err(|error| error.to_string())?;
    let owned = super::receipt::parse(&record).ok_or("Invalid privileged launch record")?;
    let Some((current, owner)) = process_info(owned.pid) else {
        let pid = i32::try_from(owned.pid).map_err(|error| error.to_string())?;
        // SAFETY: signal zero only queries whether the process exists.
        if unsafe { libc::kill(pid, 0) } != 0
            && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
        {
            return Ok(None);
        }
        return Err("Cannot verify privileged kernel identity".to_owned());
    };
    if current != owned {
        return Ok(None);
    }
    let expected = exe
        .canonicalize()
        .unwrap_or_else(|_error| exe.to_path_buf());
    if owner != 0
        || image(owned.pid).as_deref() != Some(expected.as_path())
        || process_info(owned.pid) != Some((owned, 0))
    {
        return Err("Cannot verify privileged kernel image".to_owned());
    }
    Ok(Some(owned))
}

#[cfg(test)]
mod tests {
    #[test]
    fn same_user_image_blocks_publication() -> std::io::Result<()> {
        assert!(super::ordinary_occupied(&std::env::current_exe()?)?);
        Ok(())
    }
}
