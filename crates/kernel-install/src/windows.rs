//! Queries use the process token inherited by a child, even on a worker
//! thread. An unavailable or short response cannot prove ordinary privilege.
#![allow(unsafe_code)]
pub(crate) mod sandbox;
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

use std::{
    ffi::{c_void, CStr, CString},
    fs::File,
    os::windows::{ffi::OsStrExt as _, fs::OpenOptionsExt as _},
    path::{Path, PathBuf},
};
use windows_sys::Win32::{
    Foundation::{LocalFree, ERROR_SUCCESS},
    Security::{
        Authorization::{
            ConvertSecurityDescriptorToStringSecurityDescriptorA, ConvertSidToStringSidA,
            ConvertStringSecurityDescriptorToSecurityDescriptorA, GetSecurityInfo, SetSecurityInfo,
            SDDL_REVISION_1, SE_FILE_OBJECT,
        },
        GetSecurityDescriptorDacl, TokenUser, DACL_SECURITY_INFORMATION,
        PROTECTED_DACL_SECURITY_INFORMATION, SECURITY_ATTRIBUTES, TOKEN_USER,
    },
    Storage::FileSystem::{
        CreateDirectoryW, GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION,
        FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS,
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE,
        READ_CONTROL,
    },
};

/// Each successful conversion or `GetSecurityInfo` returns a `LocalFree` allocation.
struct Local(*mut c_void);

impl Drop for Local {
    fn drop(&mut self) {
        // SAFETY: Only successful calls transferring ownership construct Local.
        unsafe { LocalFree(self.0) };
    }
}

fn denied() -> io::Error {
    io::ErrorKind::PermissionDenied.into()
}

fn user_sid() -> io::Result<String> {
    // The returned SID lives inside this buffer. Keep its TOKEN_USER header
    // aligned and do not move the buffer before converting the SID.
    #[repr(C)]
    struct User {
        header: TOKEN_USER,
        sid: [u32; 17],
    }
    let token = process_token()?;
    let mut user = User {
        header: TOKEN_USER::default(),
        sid: [0; 17],
    };
    let size = u32::try_from(std::mem::size_of::<User>()).map_err(io::Error::other)?;
    let mut returned = 0;
    // SAFETY: user has space for TOKEN_USER and SECURITY_MAX_SID_SIZE bytes.
    if unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            TokenUser,
            ptr::from_mut(&mut user).cast(),
            size,
            &mut returned,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: TokenUser succeeded and its backing buffer is still in scope.
    unsafe { sid_text(user.header.User.Sid) }
}

/// # Safety
/// `sid` must remain a valid SID for the duration of the conversion.
unsafe fn sid_text(sid: windows_sys::Win32::Security::PSID) -> io::Result<String> {
    let mut text = ptr::null_mut();
    // SAFETY: the caller holds the SID and text receives the allocated string.
    if unsafe { ConvertSidToStringSidA(sid, &mut text) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let _owned = Local(text.cast());
    // SAFETY: ConvertSidToStringSidA returned a terminated ASCII string.
    unsafe { CStr::from_ptr(text.cast()) }
        .to_str()
        .map(str::to_owned)
        .map_err(io::Error::other)
}

struct Descriptor(Local);

impl Descriptor {
    fn private(directory: bool) -> io::Result<Self> {
        let sid = user_sid()?;
        let flags = if directory { "OICI" } else { "" };
        Self::parse(&format!("D:P(A;{flags};FA;;;SY)(A;{flags};FA;;;{sid})"))
    }

    fn parse(sddl: &str) -> io::Result<Self> {
        let text = CString::new(sddl).map_err(io::Error::other)?;
        let mut out = ptr::null_mut();
        // SAFETY: text is a terminated string and out receives the descriptor.
        if unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorA(
                text.as_ptr().cast(),
                SDDL_REVISION_1,
                &mut out,
                ptr::null_mut(),
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(Local(out)))
    }

    fn read(file: &File) -> io::Result<Self> {
        let mut out = ptr::null_mut();
        // SAFETY: The file remains open and out receives the complete descriptor.
        let status = unsafe {
            GetSecurityInfo(
                file.as_raw_handle(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
                &mut out,
            )
        };
        if status != ERROR_SUCCESS || out.is_null() {
            return Err(denied());
        }
        Ok(Self(Local(out)))
    }

    const fn raw(&self) -> *mut c_void {
        (self.0).0
    }

    fn apply(&self, file: &File) -> io::Result<()> {
        let mut acl = ptr::null_mut();
        let mut present = 0;
        let mut defaulted = 0;
        // SAFETY: All three outputs are writable and the descriptor owns the ACL.
        if unsafe { GetSecurityDescriptorDacl(self.raw(), &mut present, &mut acl, &mut defaulted) }
            == 0
            || present == 0
            || acl.is_null()
        {
            return Err(denied());
        }
        // SAFETY: The handle has WRITE_DAC. The descriptor owns the ACL throughout.
        let status = unsafe {
            SetSecurityInfo(
                file.as_raw_handle(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                ptr::null_mut(),
                ptr::null_mut(),
                acl,
                ptr::null_mut(),
            )
        };
        if status != ERROR_SUCCESS {
            return Err(denied());
        }
        Ok(())
    }

    fn dacl(&self) -> io::Result<Vec<u8>> {
        let mut text = ptr::null_mut();
        // SAFETY: self owns a live descriptor and text is a writable out pointer.
        if unsafe {
            ConvertSecurityDescriptorToStringSecurityDescriptorA(
                self.raw(),
                SDDL_REVISION_1,
                DACL_SECURITY_INFORMATION,
                &mut text,
                ptr::null_mut(),
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        let _owned = Local(text.cast());
        // SAFETY: The converter returns a terminated string owned by _owned.
        let bytes = unsafe { CStr::from_ptr(text.cast()) }.to_bytes();
        // Windows may retain the auto-inheritance history bit. Require the
        // protected bit and exactly the same access entries in both cases.
        let entries = bytes
            .strip_prefix(b"D:PAI(")
            .or_else(|| bytes.strip_prefix(b"D:P("))
            .ok_or_else(denied)?;
        Ok(entries.to_vec())
    }

    fn verify(&self, file: &File, directory: bool) -> io::Result<()> {
        self.verify_links(file, directory, 1)
    }

    fn verify_links(&self, file: &File, directory: bool, links: u32) -> io::Result<()> {
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        // SAFETY: file is open for attribute reads and info is a typed output.
        if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0
            || info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
            || (info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY != 0) != directory
            || (!directory && info.nNumberOfLinks != links)
            || Self::read(file)?.dacl()? != self.dacl()?
        {
            return Err(denied());
        }
        Ok(())
    }
}

pub(super) fn protect(file: &File) -> io::Result<()> {
    let policy = Descriptor::private(false)?;
    policy.apply(file)?;
    policy.verify(file, false)
}

pub(super) fn verify_provider(file: &File) -> io::Result<(u64, u64)> {
    file_identity(file, 1)
}

fn file_identity(file: &File, links: u32) -> io::Result<(u64, u64)> {
    object_identity(file, Some(links))
}

pub(super) fn directory_identity(file: &File) -> io::Result<(u64, u64)> {
    object_identity(file, None)
}

fn object_identity(file: &File, links: Option<u32>) -> io::Result<(u64, u64)> {
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: The opened file remains live and the typed output is writable.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0
        || info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
        || (info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY != 0) != links.is_none()
        || links.is_some_and(|count| info.nNumberOfLinks != count)
    {
        return Err(denied());
    }
    let index = (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow);
    if index == 0 {
        return Err(denied());
    }
    Ok((u64::from(info.dwVolumeSerialNumber), index))
}

// Only the fake-address database may have a second name. Both names must
// resolve to this same protected identity before the child can use it.
#[cfg(feature = "singbox")]
pub(super) fn cache_identity(file: &File) -> io::Result<(u64, u64)> {
    Descriptor::private(false)?.verify_links(file, false, 2)?;
    file_identity(file, 2)
}

#[cfg(feature = "singbox")]
pub(super) fn remove_cache_link(path: &Path, expected: (u64, u64)) -> io::Result<()> {
    use windows_sys::Win32::Storage::FileSystem::DELETE;
    let link = File::options()
        .access_mode(DELETE | READ_CONTROL | FILE_READ_ATTRIBUTES)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .open(path)?;
    if cache_identity(&link)? != expected {
        return Err(denied());
    }
    dispose(&link)
}

pub(super) fn dispose(link: &File) -> io::Result<()> {
    use windows_sys::Win32::Storage::FileSystem::{
        FileDispositionInfo, SetFileInformationByHandle, FILE_DISPOSITION_INFO,
    };
    let disposition = FILE_DISPOSITION_INFO { DeleteFile: true };
    let size = u32::try_from(std::mem::size_of_val(&disposition)).map_err(io::Error::other)?;
    // SAFETY: the handle has DELETE and refers to the checked candidate name.
    // The typed, initialized disposition remains live for the whole call.
    if unsafe {
        SetFileInformationByHandle(
            link.as_raw_handle(),
            FileDispositionInfo,
            ptr::from_ref(&disposition).cast(),
            size,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub(super) fn create_for_delivery(path: &Path) -> io::Result<File> {
    use windows_sys::Win32::{
        Foundation::GENERIC_WRITE,
        Storage::FileSystem::{DELETE, WRITE_DAC},
    };
    File::options()
        .write(true)
        .access_mode(GENERIC_WRITE | FILE_READ_ATTRIBUTES | READ_CONTROL | WRITE_DAC | DELETE)
        .share_mode(0)
        .create_new(true)
        .open(path)
}

/// Keep the exclusive source handle through the rename. The zeroed flags
/// deliberately forbid replacement, including an identical concurrent draft.
pub(super) fn publish_delivery(file: &File, target: &Path) -> io::Result<()> {
    use std::mem::{offset_of, size_of, size_of_val};
    use windows_sys::Win32::Storage::FileSystem::{
        FileRenameInfo, SetFileInformationByHandle, FILE_RENAME_INFO,
    };
    let name: Vec<_> = target.as_os_str().encode_wide().collect();
    if !target.is_absolute() || name.contains(&0) || name.len() >= 32768 {
        return Err(denied());
    }
    let bytes = size_of_val(name.as_slice());
    let len = size_of::<FILE_RENAME_INFO>() + bytes;
    let mut buffer = vec![0_usize; len.div_ceil(size_of::<usize>())];
    let start = buffer.as_mut_ptr().cast::<u8>();
    let header = FILE_RENAME_INFO {
        FileNameLength: u32::try_from(bytes).map_err(io::Error::other)?,
        ..Default::default()
    };
    // SAFETY: usize provides pointer alignment for FILE_RENAME_INFO and the
    // allocation has room for its entire header plus the variable UTF-16 tail.
    unsafe { start.cast::<FILE_RENAME_INFO>().write(header) };
    // SAFETY: the separate source contains exactly `bytes` initialized bytes.
    unsafe {
        ptr::copy_nonoverlapping(
            name.as_ptr().cast::<u8>(),
            start.wrapping_add(offset_of!(FILE_RENAME_INFO, FileName)),
            bytes,
        );
    }
    let size = u32::try_from(len).map_err(io::Error::other)?;
    // SAFETY: the handle has DELETE access and buffer stays alive for the call.
    if unsafe {
        SetFileInformationByHandle(file.as_raw_handle(), FileRenameInfo, start.cast(), size)
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub(super) fn verify_file(file: &File) -> io::Result<()> {
    Descriptor::private(false)?.verify(file, false)
}

/// The outer `TempDir` supplies uniqueness and cleanup only. Create the actual
/// working directory with its private descriptor already installed. Retain a
/// handle without delete sharing until the entire candidate is released.
pub(super) struct PrivateDirectory {
    handle: File,
    path: PathBuf,
}

impl PrivateDirectory {
    pub(super) fn create(parent: &Path) -> io::Result<Self> {
        Self::open(parent, "private", false)
    }

    pub(super) fn persistent(parent: &Path, name: &str) -> io::Result<Self> {
        Self::open(parent, name, true)
    }

    fn open(parent: &Path, leaf: &str, reuse: bool) -> io::Result<Self> {
        let path = parent.canonicalize()?.join(leaf);
        let name: Vec<_> = path.as_os_str().encode_wide().chain([0]).collect();
        let policy = Descriptor::private(true)?;
        let attrs = SECURITY_ATTRIBUTES {
            nLength: u32::try_from(std::mem::size_of::<SECURITY_ATTRIBUTES>())
                .map_err(io::Error::other)?,
            lpSecurityDescriptor: policy.raw(),
            bInheritHandle: 0,
        };
        // SAFETY: name is terminated and policy owns the descriptor for this call.
        if unsafe { CreateDirectoryW(name.as_ptr(), &raw const attrs) } == 0 {
            let error = io::Error::last_os_error();
            if !reuse || error.kind() != io::ErrorKind::AlreadyExists {
                return Err(error);
            }
        }
        let handle = Self::existing(&path)?;
        Ok(Self { handle, path })
    }

    pub(crate) fn existing(path: &Path) -> io::Result<File> {
        let handle = File::options()
            .read(true)
            .access_mode(READ_CONTROL | FILE_READ_ATTRIBUTES)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .open(path)?;
        Descriptor::private(true)?.verify(&handle, true)?;
        Ok(handle)
    }

    pub(super) fn path(&self) -> &Path {
        &self.path
    }

    pub(super) fn verify(&self) -> io::Result<()> {
        Descriptor::private(true)?.verify(&self.handle, true)
    }
}

/// Both paths are host-controlled children of the same verified directory.
pub(super) fn replace_synced(source: &Path, target: &Path) -> io::Result<()> {
    use windows_sys::Win32::Storage::FileSystem::{
        MoveFileExW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH,
    };
    let source_wide: Vec<_> = source.as_os_str().encode_wide().chain([0]).collect();
    let target_wide: Vec<_> = target.as_os_str().encode_wide().chain([0]).collect();
    // SAFETY: both UTF-16 buffers are terminated and remain live for this call.
    let ok = unsafe {
        MoveFileExW(
            source_wide.as_ptr(),
            target_wide.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::Storage::FileSystem::WRITE_DAC;

    #[test]
    fn permissive_parent_does_not_grant_access_to_candidates() -> io::Result<()> {
        let parent = tempfile::tempdir()?;
        let permissive = Descriptor::parse("D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;OW)(A;OICI;FR;;;BU)")?;
        let root = File::options()
            .read(true)
            .access_mode(READ_CONTROL | WRITE_DAC)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(parent.path())?;
        permissive.apply(&root)?;
        let protected = PrivateDirectory::create(parent.path())?;
        protected.verify()?;
        for name in ["config.json", "rule.srs"] {
            let path = protected.path().join(name);
            crate::write_new_private_file(&path, b"payload")?;
            let file = File::options()
                .read(true)
                .access_mode(READ_CONTROL | FILE_READ_ATTRIBUTES | WRITE_DAC)
                .open(path)?;
            verify_file(&file)?;
            permissive.apply(&file)?;
            assert!(verify_file(&file).is_err());
        }
        Ok(())
    }
}
