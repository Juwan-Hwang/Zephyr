//! Cache content belongs to the running process and may change continuously.
//! Bind the directory and file identities without taking a writer lock.
use super::{compatible, Pool};
use crate::{
    invalid,
    private::{identity, open_private},
};
use std::{
    fs::File,
    io,
    path::{Path, PathBuf},
};

struct Held {
    handle: File,
    id: (u64, u64),
}

impl Held {
    fn optional(
        path: &Path,
        open: impl FnOnce(&Path) -> io::Result<Self>,
    ) -> io::Result<Option<Self>> {
        match path.symlink_metadata() {
            Ok(_) => open(path).map(Some),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    fn private(path: &Path) -> io::Result<Self> {
        let file = open_private(path)?;
        Ok(Self {
            id: identity(&file)?,
            handle: file,
        })
    }

    #[cfg(unix)]
    fn directory(path: &Path) -> io::Result<Self> {
        use rustix::fs::{open, Mode, OFlags};
        use std::os::unix::fs::MetadataExt as _;
        let flags = OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let file = File::from(open(path, flags, Mode::empty())?);
        let meta = file.metadata()?;
        if meta.mode() & 0o7777 != 0o700 || meta.uid() != rustix::process::geteuid().as_raw() {
            return Err(invalid());
        }
        Ok(Self {
            id: identity(&file)?,
            handle: file,
        })
    }

    #[cfg(windows)]
    fn directory(path: &Path) -> io::Result<Self> {
        let file = crate::windows::PrivateDirectory::existing(path)?;
        Ok(Self {
            id: crate::windows::directory_identity(&file)?,
            handle: file,
        })
    }

    #[cfg(windows)]
    fn database(path: &Path) -> io::Result<Self> {
        Self::private(path).or_else(|_single| {
            let (file, id) = super::hardlink::inspect(path)?;
            Ok(Self { id, handle: file })
        })
    }
}

pub(super) fn private_directory_exists(path: &Path) -> io::Result<bool> {
    Ok(Held::optional(path, Held::directory)?.is_some())
}

pub(super) fn database(path: &Path) -> io::Result<(File, (u64, u64))> {
    #[cfg(unix)]
    let file = Held::private(path)?;
    #[cfg(windows)]
    let file = Held::database(path)?;
    Ok((file.handle, file.id))
}

pub(crate) struct CacheGuard {
    home: PathBuf,
    pool: [u8; 5],
    database: Option<String>,
    objects: Vec<Option<Held>>,
}

impl CacheGuard {
    pub(in super::super) fn capture(
        home: &Path,
        pool: [u8; 5],
        database: Option<&str>,
    ) -> io::Result<Self> {
        let dir = home.join(".fake-ip");
        let mut objects = vec![Held::optional(&dir, Held::directory)?];
        compatible(home, pool, database)?;
        objects.push(Held::optional(&dir.join("allocation.lock"), Held::private)?);
        if let Some(name) = database {
            let (hash, _) = Pool::parse(name)?;
            objects.push(Held::optional(
                &dir.join(format!("{hash}.lock")),
                Held::private,
            )?);
            let path = dir.join(name);
            #[cfg(unix)]
            objects.push(Held::optional(&path, Held::private)?);
            #[cfg(windows)]
            {
                objects.push(Held::optional(
                    &path.with_extension("location"),
                    Held::private,
                )?);
                objects.push(Held::optional(&path, Held::database)?);
            }
        }
        Ok(Self {
            home: home.to_owned(),
            pool,
            database: database.map(str::to_owned),
            objects,
        })
    }

    fn identities(&self) -> impl Iterator<Item = Option<(u64, u64)>> + '_ {
        self.objects
            .iter()
            .map(|item| item.as_ref().map(|held| held.id))
    }

    pub(crate) fn confirm(&self) -> io::Result<()> {
        let current = Self::capture(&self.home, self.pool, self.database.as_deref())?;
        if self.identities().ne(current.identities()) {
            return Err(invalid());
        }
        Ok(())
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::PermissionsExt as _};

    #[test]
    fn lost_cache_cannot_be_first_use_again_even_after_restart() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let home = root.path();
        let work = tempfile::tempdir_in(home)?;
        let next = tempfile::tempdir_in(home)?;
        let name = format!("fakeip-{}-c612000110.db", "a".repeat(64));
        let pool = [198, 18, 0, 1, 16];
        let capture = || CacheGuard::capture(home, pool, Some(&name));
        let attach = |dir: &Path| super::super::Binding::attach(home, dir, &name);
        capture()?.confirm()?;
        let (running, writer) = attach(work.path())?;
        running.spawn(|| fs::write(&running.link, b"assigned"))?;
        running.finish(&writer)?;
        let db = home.join(".fake-ip").join(&name);
        let saved = home.join("original");
        fs::rename(&db, &saved)?;
        assert!(running.verify().is_err());
        assert!(capture().is_err());
        drop((writer, running));
        assert!(attach(next.path()).is_err());
        assert!(!db.exists());
        crate::write_new_private_file(&db, b"assigned")?;
        assert!(capture().is_err());
        assert!(attach(next.path()).is_err());
        fs::rename(&saved, &db)?;
        capture()?.confirm()?;
        drop(attach(next.path())?);
        fs::remove_dir_all(home.join(".fake-ip"))?;
        assert!(capture().is_err());
        assert!(compatible(home, pool, None).is_err());
        assert!(super::super::start_transient(home, [198, 18, 128, 1, 17], || Ok(())).is_err());
        compatible(home, [198, 19, 0, 1, 16], None)
    }

    #[test]
    fn admission_tracks_permissions_and_replacements_without_disturbing_the_writer(
    ) -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let home = root.path();
        let work = tempfile::tempdir_in(home)?;
        let hash = "d".repeat(64);
        let name = format!("fakeip-{hash}-c612000110.db");
        let dir = home.join(".fake-ip");
        let capture = || CacheGuard::capture(home, [198, 18, 0, 1, 16], Some(&name));
        let initial = capture()?;
        initial.confirm()?;
        assert!(!dir.exists());
        let (binding, _lease) = super::super::Binding::attach(home, work.path(), &name)?;
        assert!(initial.confirm().is_err());
        binding.spawn(|| fs::write(&binding.link, b"assigned"))?;
        let running = capture()?;
        fs::write(&binding.link, b"new mapping")?;
        running.confirm()?;
        let lock = dir.join(format!("{hash}.lock"));
        assert!(open_private(&lock)?.try_lock().is_err());
        let db = dir.join(&name);
        let shared = dir.join("allocation.lock");
        for (path, mode) in [
            (&dir, 0o700),
            (&lock, 0o600),
            (&db, 0o600),
            (&shared, 0o600),
        ] {
            fs::set_permissions(path, fs::Permissions::from_mode(mode | 0o050))?;
            assert!(capture().is_err());
            assert!(running.confirm().is_err());
            fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
            running.confirm()?;
        }
        let saved = home.join("saved");
        for path in [&lock, &db, &shared] {
            fs::rename(path, &saved)?;
            assert!(running.confirm().is_err());
            crate::write_new_private_file(path, &fs::read(&saved)?)?;
            assert!(running.confirm().is_err());
            fs::rename(&saved, path)?;
            running.confirm()?;
        }
        fs::rename(&dir, &saved)?;
        crate::private::private_directory(home, ".fake-ip")?;
        assert!(running.confirm().is_err());
        fs::remove_dir(&dir)?;
        fs::rename(&saved, &dir)?;
        running.confirm()?;
        assert!(open_private(&lock)?.try_lock().is_err());
        binding.verify()
    }
}
