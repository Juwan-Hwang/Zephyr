//! Only an admitted launch may expose persistent fake addresses. The active
//! database never participates in self-check and lives outside both the
//! disposable candidate and the removable version directory.
#[cfg(any(windows, test))]
mod hardlink;
use crate::invalid;
#[cfg(windows)]
pub(super) use hardlink::probe;
use std::{
    fs::File,
    io,
    path::{Path, PathBuf},
};

use crate::private::create_or_open;
#[cfg(unix)]
use crate::private::{identity, open_private, private_directory};
#[cfg(unix)]
use std::fs;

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
        let (hash, pool) = name
            .strip_prefix("fakeip-")
            .and_then(|value| value.strip_suffix(".db"))
            .and_then(|value| value.split_once('-'))
            .ok_or_else(invalid)?;
        if hash.len() != 64
            || pool.len() != 10
            || !hash
                .bytes()
                .chain(pool.bytes())
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        {
            return Err(invalid());
        }
        #[cfg(unix)]
        let dir = private_directory(home, ".fake-ip")?;
        #[cfg(windows)]
        let protected = crate::windows::PrivateDirectory::persistent(home, ".fake-ip")?;
        #[cfg(windows)]
        let dir = protected.path();
        let lock = create_or_open(&dir.join(format!("{hash}.lock")))?;
        lock.try_lock()?;
        let path = dir.join(name);
        let link = work.join(name);
        #[cfg(unix)]
        let database = {
            let file = create_or_open(&path)?;
            file.try_lock()?;
            file.unlock()?;
            std::os::unix::fs::symlink(&path, &link)?;
            file
        };
        #[cfg(windows)]
        let database = hardlink::attach(&path, &link)?;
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
        #[cfg(windows)]
        hardlink::verify(&self.database, &self.path, &self.link)?;
        #[cfg(unix)]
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
        let name = format!("fakeip-{}-c612000110.db", "a".repeat(64));
        let attach = |dir: &Path| Binding::attach(home, dir, &name);
        let (binding, lease) = attach(work.path())?;
        fs::write(&binding.link, b"first")?;
        assert_eq!(
            attach(next.path()).err().map(|error| error.kind()),
            Some(io::ErrorKind::WouldBlock)
        );
        let changed = name.replace("c612", "c613");
        assert_eq!(
            Binding::attach(home, next.path(), &changed)
                .err()
                .map(|e| e.kind()),
            Some(io::ErrorKind::WouldBlock)
        );
        let other = format!("fakeip-{}-c612000110.db", "b".repeat(64));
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
        let name = format!("fakeip-{}-c612000110.db", "c".repeat(64));
        let dir = home.join(".fake-ip");
        symlink(work.path(), &dir)?;
        assert!(attach(&name).is_err());
        fs::remove_file(&dir)?;
        let path = private_directory(home, ".fake-ip")?.join(&name);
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
