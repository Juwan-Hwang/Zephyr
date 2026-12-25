//! Only an admitted launch may expose persistent fake addresses. The active
//! database never participates in self-check and lives outside both the
//! disposable candidate and the removable version directory.
use crate::invalid;
use std::{
    fs::{self, File},
    io,
    path::{Path, PathBuf},
};

#[cfg(unix)]
fn private_directory(home: &Path) -> io::Result<PathBuf> {
    use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _};
    let path = home.canonicalize()?.join(".fake-ip");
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
fn open_private(path: &Path) -> io::Result<File> {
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
fn open_private(path: &Path) -> io::Result<File> {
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

fn create_or_open(path: &Path) -> io::Result<File> {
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
fn identity(file: &File) -> io::Result<(u64, u64)> {
    use std::os::unix::fs::MetadataExt as _;
    let meta = file.metadata()?;
    Ok((meta.dev(), meta.ino()))
}

#[cfg(windows)]
use crate::windows::verify_provider as identity;

// Hold the inode across readiness and HUP. The exclusive writer lease is
// separate so a stale signal plan cannot retain it after the process exits.
pub(super) struct Binding {
    #[cfg(windows)]
    _directory: crate::windows::PrivateDirectory,
    database: File,
    path: PathBuf,
    link: PathBuf,
}

impl Binding {
    pub(super) fn attach(home: &Path, work: &Path, name: &str) -> io::Result<(Self, File)> {
        // The name is derived from audited metadata, never from user JSON.
        let hash = name
            .strip_prefix("fakeip-")
            .and_then(|value| value.strip_suffix(".db"))
            .ok_or_else(invalid)?;
        if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(invalid());
        }
        #[cfg(unix)]
        let dir = private_directory(home)?;
        #[cfg(windows)]
        let protected = crate::windows::PrivateDirectory::persistent(home, ".fake-ip")?;
        #[cfg(windows)]
        let dir = protected.path();
        let lock = create_or_open(&dir.join(format!("{hash}.lock")))?;
        lock.try_lock()?;
        let path = dir.join(name);
        let database = create_or_open(&path)?;
        // Also detect an orphaned kernel still holding the database itself.
        database.try_lock()?;
        database.unlock()?;
        let link = work.join(name);
        #[cfg(unix)]
        std::os::unix::fs::symlink(&path, &link)?;
        #[cfg(windows)]
        std::os::windows::fs::symlink_file(&path, &link)?;
        let binding = Self {
            #[cfg(windows)]
            _directory: protected,
            database,
            path,
            link,
        };
        binding.verify()?;
        Ok((binding, lock))
    }

    pub(super) fn verify(&self) -> io::Result<()> {
        if fs::read_link(&self.link)? != self.path
            || identity(&self.database)? != identity(&open_private(&self.path)?)?
        {
            return Err(invalid());
        }
        Ok(())
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt as _};

    #[test]
    fn only_one_active_writer_per_profile_and_no_aliasing() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let home = root.path();
        let work = tempfile::tempdir_in(home)?;
        let next = tempfile::tempdir_in(home)?;
        let name = format!("fakeip-{}.db", "a".repeat(64));
        let attach = |dir: &Path| Binding::attach(home, dir, &name);
        let (binding, lease) = attach(work.path())?;
        fs::write(&binding.link, b"first")?;
        assert_eq!(
            attach(next.path()).err().map(|error| error.kind()),
            Some(io::ErrorKind::WouldBlock)
        );
        let other = format!("fakeip-{}.db", "b".repeat(64));
        let (unrelated, _lock) = Binding::attach(home, next.path(), &other)?;
        assert_eq!(unrelated.database.metadata()?.len(), 0);
        lease.unlock()?;
        drop(lease);
        let (reopened, _lease) = attach(next.path())?;
        assert_eq!(fs::read(&reopened.link)?, b"first");
        fs::remove_file(&reopened.link)?;
        symlink(&unrelated.path, &reopened.link)?;
        assert!(reopened.verify().is_err());
        fs::remove_file(&binding.path)?;
        crate::write_new_private_file(&binding.path, b"replacement")?;
        assert!(binding.verify().is_err());
        Ok(())
    }

    #[test]
    fn rejects_untrusted_directories_files_and_names() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let home = root.path();
        let work = tempfile::tempdir_in(home)?;
        let attach = |name: &str| Binding::attach(home, work.path(), name);
        assert!(attach("../relative").is_err());
        let name = format!("fakeip-{}.db", "c".repeat(64));
        let dir = home.join(".fake-ip");
        symlink(work.path(), &dir)?;
        assert!(attach(&name).is_err());
        fs::remove_file(&dir)?;
        let path = private_directory(home)?.join(&name);
        let foreign = home.join("other");
        crate::write_new_private_file(&foreign, b"other")?;
        symlink(&foreign, &path)?;
        assert!(attach(&name).is_err());
        fs::remove_file(&path)?;
        fs::hard_link(&foreign, &path)?;
        assert!(attach(&name).is_err());
        fs::remove_file(&path)?;
        crate::write_new_private_file(&path, &[])?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644))?;
        assert!(attach(&name).is_err());
        assert_eq!(fs::read(foreign)?, b"other");
        Ok(())
    }
}
