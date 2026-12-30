//! Counterpart of kernel-install's recovery/primary.rs. Both opens run under
//! the caller token. Never create a missing lease or accept a client path.
use std::{
    fs::File,
    os::windows::{fs::OpenOptionsExt as _, io::AsRawHandle as _},
    path::{Path, PathBuf},
};
use windows_sys::Win32::Storage::FileSystem::{
    GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_DIRECTORY,
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
    FILE_SHARE_READ,
};
use zephyr_service::protocol::ErrorCode;

pub(super) struct Witness {
    path: PathBuf,
    file: File,
}

fn identity(file: &File) -> Result<(u32, u32, u32), ErrorCode> {
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: the file remains open and info has the required layout.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0
        || info.dwFileAttributes & (FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT) != 0
        || info.nNumberOfLinks != 1
        || info.nFileSizeHigh != 0
        || info.nFileSizeLow != 0
        || (info.nFileIndexHigh == 0 && info.nFileIndexLow == 0)
    {
        return Err(ErrorCode::PolicyDenied);
    }
    Ok((
        info.dwVolumeSerialNumber,
        info.nFileIndexHigh,
        info.nFileIndexLow,
    ))
}

impl Witness {
    pub(super) fn prepare(kernels: &Path) -> Result<Self, ErrorCode> {
        let path = kernels.join(".recovery").join("primary.v1");
        // An attribute-only handle can coexist with the retiring primary's
        // deny-share reader. It pins the original identity, not the slot.
        let file = File::options()
            .access_mode(FILE_READ_ATTRIBUTES)
            .share_mode(FILE_SHARE_READ)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&path)
            .map_err(|_io| ErrorCode::PolicyDenied)?;
        identity(&file)?;
        Ok(Self { path, file })
    }

    pub(super) fn claim(&self) -> Result<File, ErrorCode> {
        let reader = File::options()
            .read(true)
            .share_mode(0)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&self.path)
            .map_err(|_io| ErrorCode::Occupied)?;
        if identity(&reader)? != identity(&self.file)? {
            return Err(ErrorCode::PolicyDenied);
        }
        Ok(reader)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn standby_witness_does_not_occupy_or_replace_the_primary() -> std::io::Result<()> {
        let home = std::env::temp_dir().join(format!("zephyr-slot-{}", std::process::id()));
        std::fs::create_dir(&home)?;
        let directory = home.join(".recovery");
        std::fs::create_dir(&directory)?;
        let path = directory.join("primary.v1");
        assert!(Witness::prepare(&home).is_err());
        std::fs::write(&path, [1])?;
        assert!(Witness::prepare(&home).is_err());
        std::fs::write(&path, [])?;
        {
            let old = File::options().read(true).share_mode(0).open(&path)?;
            let mut next =
                Witness::prepare(&home).map_err(|e| std::io::Error::other(e.as_str()))?;
            let standby = Witness::prepare(&home).map_err(|e| std::io::Error::other(e.as_str()))?;
            assert!(next.claim().is_err());
            drop(old);
            let running = next
                .claim()
                .map_err(|e| std::io::Error::other(e.as_str()))?;
            let duplicate = running.try_clone()?;
            drop(running);
            assert!(standby.claim().is_err());
            drop(duplicate);
            assert!(standby.claim().is_ok());
            next.path = directory.join("substitute");
            std::fs::write(&next.path, [])?;
            assert!(matches!(next.claim(), Err(ErrorCode::PolicyDenied)));
        }
        std::fs::remove_dir_all(home)
    }
}
