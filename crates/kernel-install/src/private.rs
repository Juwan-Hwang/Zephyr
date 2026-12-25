//! Private files shared by self-check, runtime caches and recovery.
#[cfg(unix)]
use crate::invalid;
#[cfg(unix)]
use std::{fs, path::PathBuf};
use std::{
    fs::{File, OpenOptions},
    io::{self, Write as _},
    path::Path,
};

/// The caller owns cleanup of its private staging area on failure. A failed
/// permission check can leave an empty file, but never any of the payload.
pub fn write_new_private_file(path: &Path, bytes: &[u8]) -> io::Result<()> {
    #[cfg(windows)]
    let secure = crate::windows::protect;
    #[cfg(not(windows))]
    let secure = |_: &File| Ok(());
    create(path, bytes, secure)
}

fn create(
    path: &Path,
    bytes: &[u8],
    secure: impl FnOnce(&File) -> io::Result<()>,
) -> io::Result<()> {
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(0o600);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        use windows_sys::Win32::{
            Foundation::GENERIC_WRITE,
            Storage::FileSystem::{FILE_READ_ATTRIBUTES, READ_CONTROL, WRITE_DAC},
        };
        opts.access_mode(GENERIC_WRITE | FILE_READ_ATTRIBUTES | READ_CONTROL | WRITE_DAC)
            .share_mode(0);
    }
    let mut file = opts.open(path)?;
    secure(&file)?;
    file.write_all(bytes)?;
    file.sync_all()
}

#[cfg(unix)]
pub(super) fn private_directory(home: &Path, name: &str) -> io::Result<PathBuf> {
    use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _};
    let path = home.canonicalize()?.join(name);
    match fs::DirBuilder::new().mode(0o700).create(&path) {
        Ok(()) => File::open(home)?.sync_all()?,
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    let meta = path.symlink_metadata()?;
    if !meta.is_dir()
        || meta.mode() & 0o7777 != 0o700
        || meta.uid() != rustix::process::geteuid().as_raw()
    {
        return Err(invalid());
    }
    Ok(path)
}

#[cfg(unix)]
pub(super) fn open_private(path: &Path) -> io::Result<File> {
    use rustix::fs::{open, Mode, OFlags};
    use std::os::unix::fs::MetadataExt as _;
    let flags = OFlags::RDWR | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let file = File::from(open(path, flags, Mode::empty())?);
    let meta = file.metadata()?;
    if !meta.is_file()
        || meta.mode() & 0o7777 != 0o600
        || meta.nlink() != 1
        || meta.uid() != rustix::process::geteuid().as_raw()
    {
        return Err(invalid());
    }
    Ok(file)
}

#[cfg(windows)]
pub(super) fn open_private(path: &Path) -> io::Result<File> {
    use std::os::windows::fs::OpenOptionsExt as _;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ, FILE_SHARE_WRITE,
    };
    let file = File::options()
        .read(true)
        .write(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .open(path)?;
    crate::windows::verify_file(&file)?;
    Ok(file)
}

pub(super) fn create_or_open(path: &Path) -> io::Result<File> {
    match crate::write_new_private_file(path, &[]) {
        Ok(()) => {
            #[cfg(unix)]
            File::open(path.parent().ok_or_else(invalid)?)?.sync_all()?;
        }
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    open_private(path)
}

#[cfg(unix)]
pub(super) fn identity(file: &File) -> io::Result<(u64, u64)> {
    use std::os::unix::fs::MetadataExt as _;
    let meta = file.metadata()?;
    Ok((meta.dev(), meta.ino()))
}

#[cfg(windows)]
pub(super) fn identity(file: &File) -> io::Result<(u64, u64)> {
    crate::windows::verify_provider(file)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn permission_failure_writes_no_payload_or_replacement() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("private");
        let result = create(&path, b"payload", |_| {
            Err(io::ErrorKind::PermissionDenied.into())
        });
        assert_eq!(
            result.err().map(|e| e.kind()),
            Some(io::ErrorKind::PermissionDenied)
        );
        assert!(write_new_private_file(&path, b"replacement").is_err());
        assert_eq!(path.metadata()?.len(), 0);
        Ok(())
    }
}
