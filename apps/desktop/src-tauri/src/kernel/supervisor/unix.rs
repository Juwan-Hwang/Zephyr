use std::process::{Child, Command};

/// Only signal a child we have not reaped. The caller serializes `try_wait`
/// and stop on the same handle. Never signal the group after reaping its leader.
pub(super) fn request_stop(child: &Child) -> bool {
    let Ok(pid) = libc::pid_t::try_from(child.id()) else {
        return false;
    };
    if pid <= 1 {
        return false;
    }
    // SAFETY: the unreaped child pins this PID. Signal its own group only if
    // it is still the leader, otherwise signal the individual child.
    let group = unsafe { libc::getpgid(pid) };
    let target = if group == pid { -pid } else { pid };
    // SAFETY: target is the pinned child or its group, never 0 or -1.
    unsafe { libc::kill(target, libc::SIGTERM) == 0 }
}

pub(super) fn configure(cmd: &mut Command) {
    use std::os::unix::process::CommandExt as _;
    // Place the kernel in its own process group so we can kill the entire
    // group (including any child processes the kernel may spawn) without
    // affecting the Tauri main process.
    cmd.process_group(0);
    #[cfg(target_os = "linux")]
    {
        // Ask Linux to send SIGTERM to the child when its parent
        // (the Tauri main process) dies — even from SIGKILL.
        // This prevents the kernel from becoming an orphan process.
        #[allow(clippy::cast_possible_wrap)]
        let parent_pid = std::process::id() as libc::pid_t;
        // SAFETY: pre_exec runs between fork and exec; prctl and getppid
        // are async-signal-safe syscalls with no memory safety implications.
        #[allow(clippy::multiple_unsafe_ops_per_block)]
        unsafe {
            cmd.pre_exec(move || {
                if libc::prctl(
                    libc::PR_SET_PDEATHSIG,
                    libc::SIGTERM as libc::c_ulong,
                    0 as libc::c_ulong,
                    0 as libc::c_ulong,
                    0 as libc::c_ulong,
                ) == -1
                {
                    return Err(std::io::Error::last_os_error());
                }
                // Prevent race condition if parent died before prctl was set.
                // getppid is async-signal-safe.
                // Use from_raw_os_error to avoid heap allocation (not
                // async-signal-safe) in the pre_exec closure.
                if libc::getppid() != parent_pid {
                    return Err(std::io::Error::from_raw_os_error(libc::ESRCH));
                }
                Ok(())
            });
        }
    }
}
