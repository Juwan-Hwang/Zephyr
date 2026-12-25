//! Only an admitted launch may expose persistent fake addresses. The active
//! database never participates in self-check and lives outside both the
//! disposable candidate and the removable version directory.
#[cfg(any(windows, test))]
mod hardlink;
use super::RuntimeLease;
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

// A second allocator must never reassign an address retained by a client.
// Compare the containing networks, but preserve host bits for identity: the
// same prefix with a different start has a different allocation history.
#[derive(Clone, Copy, Eq, PartialEq)]
struct Pool {
    start: u32,
    bits: u8,
}

impl Pool {
    fn parse(name: &str) -> io::Result<(&str, Self)> {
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
        let mut bytes = [0; 5];
        hex::decode_to_slice(pool, &mut bytes).map_err(|_hex| invalid())?;
        let [a, b, c, d, bits] = bytes;
        if bits > 32 {
            return Err(invalid());
        }
        Ok((
            hash,
            Self {
                start: u32::from_be_bytes([a, b, c, d]),
                bits,
            },
        ))
    }

    fn check(self, dir: &Path, hash: &str) -> io::Result<()> {
        let prefix = format!("fakeip-{hash}-");
        for item in std::fs::read_dir(dir)? {
            let leaf = item?.file_name();
            let name = leaf.to_str().ok_or_else(invalid)?;
            if !name.starts_with(&prefix) || !name.ends_with(".db") {
                continue;
            }
            let (_, prior) = Self::parse(name)?;
            let common = (prior.start ^ self.start).leading_zeros();
            if prior != self && common >= u32::from(prior.bits.min(self.bits)) {
                return Err(invalid());
            }
        }
        Ok(())
    }
}

/// Read names only. Preflight cannot create a cache directory or take over a
/// live database. Repeat under the profile writer lease before attaching it.
pub(super) fn compatible(home: &Path, name: &str) -> io::Result<()> {
    let (hash, pool) = Pool::parse(name)?;
    let dir = home.join(".fake-ip");
    match dir.symlink_metadata() {
        Ok(meta) if meta.is_dir() && !meta.is_symlink() => pool.check(&dir, hash),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        _ => Err(invalid()),
    }
}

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
    pub(super) fn attach(home: &Path, work: &Path, name: &str) -> io::Result<(Self, RuntimeLease)> {
        let (hash, range) = Pool::parse(name)?;
        #[cfg(unix)]
        let dir = private_directory(home, ".fake-ip")?;
        #[cfg(windows)]
        let protected = crate::windows::PrivateDirectory::persistent(home, ".fake-ip")?;
        #[cfg(windows)]
        let dir = protected.path();
        let lock = create_or_open(&dir.join(format!("{hash}.lock")))?;
        lock.try_lock()?;
        // A concurrent fork can retain a copy of this file description
        // until exec. Unlock explicitly even on a rejected pool or mount.
        let lease = RuntimeLease(Some(lock));
        range.check(&dir, hash)?;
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
        Ok((binding, lease))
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
    fn overlapping_allocators_are_blocked_before_and_after_retirement() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let home = root.path();
        let work = tempfile::tempdir_in(home)?;
        let next = tempfile::tempdir_in(home)?;
        let name = |range: &str| format!("fakeip-{}-{range}.db", "a".repeat(64));
        let original = name("c612000110");
        compatible(home, &original)?;
        assert!(!home.join(".fake-ip").exists());
        let (binding, lease) = Binding::attach(home, work.path(), &original)?;
        std::fs::write(&binding.link, b"previous")?;
        let blocked = [
            "c612000111",
            "c61200010f",
            "c612800111",
            "c612000210",
            "c612000100",
            "c612000121",
        ];
        for pool in blocked {
            assert!(compatible(home, &name(pool)).is_err());
        }
        compatible(home, &original)?;
        compatible(home, &name("c613000110"))?;
        // Model a concurrent fork retaining this descriptor through the
        // next admission, without introducing a timing-dependent subprocess.
        let inherited = lease.0.as_ref().ok_or_else(invalid)?.try_clone()?;
        drop(lease);
        for pool in blocked {
            assert_eq!(
                Binding::attach(home, next.path(), &name(pool))
                    .err()
                    .map(|e| e.kind()),
                Some(io::ErrorKind::InvalidData)
            );
            assert!(!next.path().join(name(pool)).exists());
        }
        let (restored, _lock) = Binding::attach(home, next.path(), &original)?;
        drop(inherited);
        assert_eq!(std::fs::read(restored.link)?, b"previous");
        Ok(())
    }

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
