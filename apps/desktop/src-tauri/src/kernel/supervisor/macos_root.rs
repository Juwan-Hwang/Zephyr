use super::OwnedPid;
use std::mem::{size_of, MaybeUninit};

pub(super) fn identity(pid: u32) -> Option<OwnedPid> {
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
    let started_at = data
        .pbi_start_tvsec
        .checked_mul(1_000_000)?
        .checked_add(data.pbi_start_tvusec)?;
    Some(OwnedPid { pid, started_at })
}
