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
    let mut file = create_exclusive(path)?;
    secure(&file)?;
    file.write_all(bytes)?;
    file.sync_all()
}

fn create_exclusive(path: &Path) -> io::Result<File> {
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
    opts.open(path)
}

/// A private, short-lived configuration alongside the active file. Register
/// cleanup before the first payload byte and refuse to remove a replacement.
pub struct PrivateCandidate {
    path: std::path::PathBuf,
    id: (u64, u64),
    held: Option<File>,
}

impl PrivateCandidate {
    pub(super) fn release(mut self) -> io::Result<File> {
        let file = self.reopen()?;
        self.path.clear();
        Ok(file)
    }

    pub fn write(path: &Path, bytes: &[u8]) -> io::Result<Self> {
        let mut file = create_exclusive(path)?;
        #[cfg(windows)]
        crate::windows::protect(&file)?;
        let mut owner = Self {
            path: path.to_owned(),
            id: identity(&file)?,
            held: None,
        };
        let written = file.write_all(bytes).and_then(|()| file.sync_all());
        // Windows creates with exclusive sharing until the ACL is installed.
        drop(file);
        written?;
        owner.held = Some(owner.reopen()?);
        Ok(owner)
    }

    fn reopen(&self) -> io::Result<File> {
        let file = open_private(&self.path)?;
        if identity(&file)? != self.id {
            return Err(crate::invalid());
        }
        Ok(file)
    }

    /// Compare against the actual delivery without allocating based on the
    /// current length of a mutable file. Close all handles before unlinking.
    pub fn finish(mut self, bytes: &[u8]) -> io::Result<()> {
        use std::io::Read as _;
        let mut file = self.reopen()?;
        let mut block = [0; 16384];
        for chunk in bytes.chunks(block.len()) {
            let part = block.get_mut(..chunk.len()).ok_or_else(crate::invalid)?;
            file.read_exact(part)?;
            if part != chunk {
                return Err(crate::invalid());
            }
        }
        if file.read(&mut block)? != 0 {
            return Err(crate::invalid());
        }
        drop(file);
        self.cleanup()
    }

    fn cleanup(&mut self) -> io::Result<()> {
        if self.path.as_os_str().is_empty() {
            return Ok(());
        }
        drop(self.reopen()?);
        drop(self.held.take());
        std::fs::remove_file(&self.path)?;
        self.path.clear();
        Ok(())
    }
}

impl Drop for PrivateCandidate {
    fn drop(&mut self) {
        let _ = self.cleanup();
    }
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
    fn candidate_cleanup_preserves_other_files_and_rejects_edits() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("candidate");
        let bytes = vec![9; 16385];
        let guard = PrivateCandidate::write(&path, &bytes)?;
        assert!(PrivateCandidate::write(&path, b"other").is_err());
        guard.finish(&bytes)?;
        assert!(!path.try_exists()?);
        drop(PrivateCandidate::write(&path, b"cancelled")?);
        assert!(!path.try_exists()?);
        let changed = PrivateCandidate::write(&path, &bytes)?;
        std::fs::write(&path, b"modified")?;
        assert!(changed.finish(&bytes).is_err());
        assert!(!path.try_exists()?);
        #[cfg(unix)]
        {
            let replaced = PrivateCandidate::write(&path, &bytes)?;
            std::fs::remove_file(&path)?;
            write_new_private_file(&path, &bytes)?;
            assert!(replaced.finish(&bytes).is_err());
            assert_eq!(std::fs::read(&path)?, bytes);
        }
        Ok(())
    }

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
