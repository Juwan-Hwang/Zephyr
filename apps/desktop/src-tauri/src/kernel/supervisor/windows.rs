use std::os::windows::io::AsRawHandle as _;
use windows_sys::Win32::{Foundation::FILETIME, System::Threading::GetProcessTimes};

pub(super) fn identity(child: &std::process::Child) -> Option<super::OwnedPid> {
    let mut created = FILETIME::default();
    let mut exited = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    // SAFETY: Child owns the live handle and each output has its own FILETIME.
    let ok = unsafe {
        GetProcessTimes(
            child.as_raw_handle(),
            &mut created,
            &mut exited,
            &mut kernel,
            &mut user,
        )
    };
    (ok != 0).then_some(super::OwnedPid {
        pid: child.id(),
        started_at: (u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime),
    })
}
