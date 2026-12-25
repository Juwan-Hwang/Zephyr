//! Queries use the process token inherited by a child, even on a worker
//! thread. An unavailable or short response cannot prove ordinary privilege.
#![allow(unsafe_code)]
use std::{
    io,
    os::windows::io::{AsRawHandle as _, FromRawHandle as _, OwnedHandle},
    ptr,
};
use windows_sys::Win32::{
    Security::{GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY},
    System::Threading::{GetCurrentProcess, OpenProcessToken},
};

fn process_token() -> io::Result<OwnedHandle> {
    // SAFETY: This returns a borrowed pseudo-handle to the calling process.
    let process = unsafe { GetCurrentProcess() };
    let mut handle = ptr::null_mut();
    // SAFETY: The process is live and handle is a writable out parameter.
    if unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut handle) } == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: Successful OpenProcessToken transfers a fresh, owned handle.
    Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
}

pub(super) fn elevated() -> io::Result<bool> {
    let token = process_token()?;
    let mut elevation = TOKEN_ELEVATION { TokenIsElevated: 1 };
    let size = u32::try_from(std::mem::size_of::<TOKEN_ELEVATION>()).map_err(io::Error::other)?;
    let mut returned = 0;
    // SAFETY: The token has TOKEN_QUERY and the typed output is exactly size bytes.
    let ok = unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            TokenElevation,
            ptr::from_mut(&mut elevation).cast(),
            size,
            &mut returned,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    if returned != size {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(elevation.TokenIsElevated != 0)
}
