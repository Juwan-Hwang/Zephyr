//! Create-only writes shared by the desktop and the native candidate store.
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
