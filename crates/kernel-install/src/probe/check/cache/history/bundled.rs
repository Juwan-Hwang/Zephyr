//! Mihomo has one cache.db in its working directory, independent of the
//! installation root shared by all the address allocators.
use super::super::{allocating, RuntimeLease};
use super::{
    digest, fingerprint, guard, invalid, prior_layout, Pool, Receipt, ACTIVE, HISTORY, SEALED,
};
use crate::private::{create_or_open, identity, open_private};
use std::{
    fs::File,
    io,
    path::{Path, PathBuf},
    sync::Arc,
};

#[derive(Clone, PartialEq, Eq)]
pub struct BundledPool {
    root: PathBuf,
    core: PathBuf,
    range: [u8; 5],
    persistent: bool,
}

impl BundledPool {
    #[must_use]
    pub fn new(root: &Path, core: &Path, range: [u8; 5], persistent: bool) -> Self {
        Self {
            root: root.to_owned(),
            core: core.to_owned(),
            range,
            persistent,
        }
    }

    fn name(&self) -> String {
        format!("bundled-{}", hex::encode(self.range))
    }

    fn marker(&self) -> PathBuf {
        self.root.join(HISTORY).join(self.name())
    }

    fn lock(&self) -> PathBuf {
        self.root
            .join(".fake-ip")
            .join(format!("writer-{}", self.name()))
    }

    // Check the same file Mihomo opens, never an alternate copy. The pinned
    // binary creates cache.db with the process umask, usually 0644 on Unix.
    fn database(&self) -> io::Result<(File, [u8; 32])> {
        self.open_database(false)
    }

    fn open_database(&self, for_sync: bool) -> io::Result<(File, [u8; 32])> {
        #[cfg(unix)]
        let file = {
            use std::os::unix::fs::MetadataExt as _;
            let _ = for_sync;
            let file = crate::provider_file::open_below(&self.core, "cache.db")?;
            let meta = file.metadata()?;
            if !meta.is_file()
                || meta.nlink() != 1
                || meta.mode() & 0o7022 != 0
                || meta.uid() != rustix::process::geteuid().as_raw()
            {
                return Err(invalid());
            }
            file
        };
        #[cfg(windows)]
        let file = {
            use std::os::windows::fs::OpenOptionsExt as _;
            use windows_sys::Win32::Storage::FileSystem::{
                FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ, FILE_SHARE_WRITE,
            };
            let file = File::options()
                .read(true)
                // FlushFileBuffers needs write access, but previews do not.
                .write(for_sync)
                .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
                .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
                .open(self.core.join("cache.db"))?;
            crate::windows::verify_provider(&file)?;
            file
        };
        let id = fingerprint(&file, identity(&file)?)?;
        Ok((file, id))
    }

    fn inspect(&self, preview: bool) -> io::Result<Option<Receipt>> {
        let pool = Pool::from_bytes(self.range)?;
        prior_layout(&self.root, pool)?;
        let allocations = self.root.join(".fake-ip");
        if guard::private_directory_exists(&allocations)? {
            pool.check(&allocations, None)?;
        }
        let history = self.root.join(HISTORY);
        if guard::private_directory_exists(&history)? {
            pool.check(&history, self.persistent.then(|| self.name()).as_deref())?;
        }
        if !self.marker().try_exists()? {
            if self.persistent && self.core.join("cache.db").try_exists()? {
                self.database()?;
            }
            return Ok(None);
        }
        // A zero-byte record is a transient or legacy allocation. No new
        // process can ever prove continuity for either one.
        let receipt = Receipt::read(&self.marker())?;
        let (file, id) = self.database()?;
        if !self.persistent || id != receipt.identity || file.metadata()?.len() == 0 {
            return Err(invalid());
        }
        match receipt.state {
            SEALED if digest(&file)? == receipt.digest => Ok(Some(receipt)),
            ACTIVE
                if preview
                    && matches!(
                        open_private(&self.lock())?.try_lock(),
                        Err(std::fs::TryLockError::WouldBlock)
                    ) =>
            {
                Ok(Some(receipt))
            }
            _ => Err(invalid()),
        }
    }

    /// Read-only restart / rollback check. A live writer still has to exit
    /// cleanly and seal the same file before a replacement can acquire it.
    pub fn check(&self) -> io::Result<()> {
        self.inspect(true).map(drop)
    }

    /// Publish immediately before spawn or dispatch. Drop alone never
    /// retracts a possibly delivered allocation, including on cancellation.
    pub fn reserve(&self) -> io::Result<BundledWriter> {
        std::fs::create_dir_all(&self.root)?;
        if !self.root.symlink_metadata()?.is_dir() {
            return Err(invalid());
        }
        #[cfg(unix)]
        let dir = &crate::private::private_directory(&self.root, ".fake-ip")?;
        #[cfg(windows)]
        let dir_guard = crate::windows::PrivateDirectory::persistent(&self.root, ".fake-ip")?;
        #[cfg(windows)]
        let dir = dir_guard.path();
        let _allocation = allocating(dir)?;
        let previous = self.inspect(false)?;
        #[cfg(unix)]
        let history = crate::private::private_directory(&self.root, HISTORY)?;
        #[cfg(windows)]
        let _history = crate::windows::PrivateDirectory::persistent(&self.root, HISTORY)?;
        let lock = create_or_open(&self.lock())?;
        lock.try_lock()?;
        let lease = RuntimeLease(Some(Arc::new(lock)));
        let path = self.marker();
        let active = if self.persistent {
            if previous.is_none() && !self.core.join("cache.db").try_exists()? {
                crate::write_new_private_file(&self.core.join("cache.db"), &[])?;
            }
            let (file, id) = self.database()?;
            if previous.is_some_and(|before| before.identity != id) {
                return Err(invalid());
            }
            let active = Receipt {
                state: ACTIVE,
                identity: id,
                digest: digest(&file)?,
            };
            if let Some(before) = previous {
                if active.digest != before.digest {
                    return Err(invalid());
                }
                before.replace(&path, active)?;
            } else {
                crate::write_new_private_file(&path, &active.encode())?;
            }
            Some(active)
        } else {
            crate::write_new_private_file(&path, &[])?;
            None
        };
        #[cfg(unix)]
        File::open(history)?.sync_all()?;
        Ok(BundledWriter {
            pool: self.clone(),
            previous,
            active,
            marker: open_private(&path)?,
            _lease: lease,
        })
    }
}

/// Held by the process which actually received the configuration. Only a
/// clean, observed exit can turn its active checkpoint into a reusable one.
pub struct BundledWriter {
    pool: BundledPool,
    previous: Option<Receipt>,
    active: Option<Receipt>,
    marker: File,
    _lease: RuntimeLease,
}

impl BundledWriter {
    fn confirm(&self) -> io::Result<()> {
        let path = self.pool.marker();
        if identity(&self.marker)? != identity(&open_private(&path)?)? {
            return Err(invalid());
        }
        if let Some(active) = self.active {
            if Receipt::read(&path)? != active {
                return Err(invalid());
            }
        } else if self.marker.metadata()?.len() != 0 {
            return Err(invalid());
        }
        Ok(())
    }

    /// A full PUT resets a transient pool even on the same process. Only
    /// the original persistent writer can continue through that reload.
    #[must_use]
    pub fn continues(&self, pool: &BundledPool) -> bool {
        self.pool == *pool
            && self.confirm().is_ok()
            && self.active.is_some_and(|active| {
                self.pool.database().is_ok_and(|(file, id)| {
                    id == active.identity && file.metadata().is_ok_and(|m| m.len() > 0)
                })
            })
    }

    /// Only a definite failure before dispatch may undo this reservation.
    pub fn unsent(self) -> io::Result<()> {
        let _allocation = allocating(&self.pool.root.join(".fake-ip"))?;
        self.confirm()?;
        let path = self.pool.marker();
        drop(self.marker);
        if let Some(previous) = self.previous {
            self.active.ok_or_else(invalid)?.replace(&path, previous)
        } else {
            std::fs::remove_file(&path)?;
            #[cfg(unix)]
            File::open(path.parent().ok_or_else(invalid)?)?.sync_all()?;
            Ok(())
        }
    }

    pub fn finish(self) -> io::Result<()> {
        let Some(active) = self.active else {
            return Ok(());
        };
        self.confirm()?;
        let (file, id) = self.pool.open_database(true)?;
        if id != active.identity || file.metadata()?.len() == 0 {
            return Err(invalid());
        }
        file.sync_all()?;
        let sealed = Receipt {
            state: SEALED,
            digest: digest(&file)?,
            ..active
        };
        drop(self.marker);
        active.replace(&self.pool.marker(), sealed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    const RANGE: [u8; 5] = [198, 18, 0, 1, 16];

    #[test]
    fn preview_and_unsent_allow_retry_but_lost_reply_and_exit_keep_transient_range(
    ) -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let home = root.path();
        let pool = BundledPool::new(home, home, RANGE, false);
        let other = BundledPool::new(home, home, [198, 18, 0, 1, 17], true);
        pool.check()?;
        assert!(!pool.marker().exists());
        other.check()?;
        let first = pool.reserve()?;
        assert!(!first.continues(&pool));
        assert!(!first.continues(&other));
        assert!(other.check().is_err());
        assert!(pool.reserve().is_err());
        first.unsent()?;
        other.reserve()?.unsent()?;
        let second = pool.reserve()?;
        assert!(!second.continues(&pool));
        second.finish()?;
        assert!(pool.reserve().is_err());
        assert!(other.check().is_err());
        assert!(BundledPool::new(home, home, RANGE, true).check().is_err());
        Ok(())
    }

    #[test]
    fn durable_restart_requires_same_file_and_contents_after_a_clean_exit() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let home = root.path();
        let pool = BundledPool::new(home, home, RANGE, true);
        let transient = BundledPool::new(home, home, RANGE, false);
        let database = home.join("cache.db");
        let first = pool.reserve()?;
        fs::write(&database, b"first")?;
        assert!(first.continues(&pool));
        assert!(!first.continues(&transient));
        pool.check()?;
        assert!(pool.reserve().is_err());
        first.finish()?;
        assert!(transient.check().is_err());
        pool.reserve()?.unsent()?;
        let next = pool.reserve()?;
        fs::write(&database, b"later")?;
        next.finish()?;
        for contents in [b"first".as_slice(), b""] {
            fs::write(&database, contents)?;
            assert!(pool.check().is_err());
            assert!(pool.reserve().is_err());
        }
        fs::write(&database, b"later")?;
        pool.check()?;
        let original = home.join("original");
        fs::rename(&database, &original)?;
        assert!(pool.check().is_err());
        assert!(pool.reserve().is_err());
        fs::write(&database, b"later")?;
        assert!(pool.reserve().is_err());
        fs::remove_file(&database)?;
        fs::rename(&original, &database)?;
        drop(pool.reserve()?);
        assert!(pool.check().is_err());
        assert!(pool.reserve().is_err());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn unsent_never_removes_another_reservation() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let home = root.path();
        let pool = BundledPool::new(home, home, RANGE, false);
        let writer = pool.reserve()?;
        fs::remove_file(pool.marker())?;
        crate::write_new_private_file(&pool.marker(), &[])?;
        assert!(writer.unsent().is_err());
        assert!(pool.check().is_err());
        Ok(())
    }
}
