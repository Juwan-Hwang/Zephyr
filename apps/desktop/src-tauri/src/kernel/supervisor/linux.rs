//! Process identity uses the kernel's boot-relative start tick, never wall time.
use super::OwnedPid;
use std::os::fd::{FromRawFd as _, OwnedFd};
use std::path::Path;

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
    for candidate in std::fs::read_dir("/proc")?.flatten() {
        let Some(pid) = candidate
            .file_name()
            .to_str()
            .and_then(|value| value.parse::<u32>().ok())
        else {
            continue;
        };
        if std::fs::read_link(candidate.path().join("exe"))
            .as_ref()
            .ok()
            != Some(&image)
        {
            continue;
        }
        if identity(pid).is_some_and(|id| Some(id) != tracked && matches_record(id, &image, &cwd)) {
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

#[cfg(test)]
mod tests {
    use super::*;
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
