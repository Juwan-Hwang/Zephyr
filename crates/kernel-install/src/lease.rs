//! The lock file has a stable name outside the removable build. Keep the shared
//! handle alive for as long as any candidate, primary, helper or rollback needs it.
use crate::{child_dir, invalid};
use std::{
    fs::{self, File},
    io,
    path::{Path, PathBuf},
};
use zephyr_kernel::{dist::InstallPlan, extension::pinned_plan, KernelKind};

fn lock_file(home: &Path, plan: &InstallPlan) -> io::Result<File> {
    let locks = child_dir(home, ".leases")?;
    let path = locks.join(plan.expected_sha256.as_str());
    let mut options = File::options();
    options.read(true).write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    match options.open(&path) {
        Ok(file) => Ok(file),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            if !path.symlink_metadata()?.is_file() {
                return Err(invalid());
            }
            File::options().read(true).write(true).open(path)
        }
        Err(error) => Err(error),
    }
}

/// Release explicitly before close, including on filesystems that defer close.
pub(super) struct Lease(File);

impl Drop for Lease {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

pub(super) fn acquire(home: &Path, plan: &InstallPlan) -> io::Result<Lease> {
    let file = lock_file(home, plan)?;
    file.try_lock_shared()?;
    Ok(Lease(file))
}

/// Returning this value is the commit point. At this point the build is
/// unavailable, even if syncing or reclaiming disk space subsequently fails.
#[must_use = "invalidate installation evidence before finishing cleanup"]
pub struct RetiredBuild {
    _exclusive: Lease,
    versions: PathBuf,
    retired: PathBuf,
}

impl RetiredBuild {
    pub fn cleanup(self) -> io::Result<()> {
        self.cleanup_with(sync_dir, |path| fs::remove_dir_all(path))
    }

    fn cleanup_with(
        self,
        sync: impl Fn(&Path) -> io::Result<()>,
        delete: impl FnOnce(&Path) -> io::Result<()>,
    ) -> io::Result<()> {
        let parent = self.retired.parent().ok_or_else(invalid)?;
        sync(&self.versions)?;
        sync(parent)?;
        if is_directory(&self.retired)? {
            delete(&self.retired)?;
        }
        sync(parent)
    }
}

fn sync_dir(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    File::open(path)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

fn is_directory(path: &Path) -> io::Result<bool> {
    match path.symlink_metadata() {
        Ok(meta) if meta.is_dir() => Ok(true),
        Ok(_) => Err(invalid()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

/// Retire only a pinned extension. Repeating the operation while the build is
/// absent reclaims a previous interrupted retirement under the same lease.
pub fn uninstall(root: &Path, kind: KernelKind) -> io::Result<RetiredBuild> {
    let plan = pinned_plan(kind).map_err(io::Error::other)?;
    remove(root, &plan)
}

pub(super) fn remove(root: &Path, plan: &InstallPlan) -> io::Result<RetiredBuild> {
    let home = root.join(plan.kind.id());
    let versions = home.join("versions");
    let target = versions.join(plan.expected_sha256.as_str());
    for dir in [&home, &versions] {
        if !dir.symlink_metadata()?.is_dir() {
            return Err(invalid());
        }
    }
    let file = lock_file(&home, plan)?;
    file.try_lock()?;
    let exclusive = Lease(file);
    let retired = child_dir(&home, ".retired")?.join(plan.expected_sha256.as_str());
    if is_directory(&target)? {
        if is_directory(&retired)? {
            fs::remove_dir_all(&retired)?;
        }
        fs::rename(target, &retired)?;
    }
    Ok(RetiredBuild {
        _exclusive: exclusive,
        versions,
        retired,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{StagedBuild, VerifiedBuild};
    use std::error::Error;

    #[test]
    fn malformed_store_and_lock_are_never_reinstallable() -> Result<(), Box<dyn Error>> {
        use crate::transfer::Failure;
        for component in ["versions", ".leases"] {
            let root = tempfile::tempdir()?;
            let (plan, bytes) = crate::tests::fixture(b"first", false)?;
            let dir = StagedBuild::extract(root.path(), plan.clone(), &bytes)?.publish()?;
            let path = root.path().join(plan.kind.id()).join(component);
            if component == "versions" {
                fs::rename(&path, root.path().join("backup"))?;
            }
            fs::write(&path, b"unrelated")?;
            assert!(matches!(
                VerifiedBuild::lookup_plan(root.path(), plan.clone()),
                Err(Failure::Store)
            ));
            assert!(remove(root.path(), &plan).is_err());
            assert_eq!(fs::read(path)?, b"unrelated");
            if component == ".leases" {
                assert!(dir.exists());
            }
        }
        Ok(())
    }

    #[test]
    fn only_absent_directories_allow_a_new_download() -> Result<(), Box<dyn Error>> {
        use crate::transfer::Failure;
        let root = tempfile::tempdir()?;
        let (plan, bytes) = crate::tests::fixture(b"first", false)?;
        let lookup = || VerifiedBuild::lookup_plan(root.path(), plan.clone());
        assert!(matches!(lookup(), Ok(None)));
        let dir = StagedBuild::extract(root.path(), plan.clone(), &bytes)?.publish()?;
        let lock = lock_file(&root.path().join(plan.kind.id()), &plan)?;
        lock.try_lock()?;
        assert!(matches!(lookup(), Err(Failure::Busy)));
        lock.unlock()?;
        assert!(matches!(lookup(), Ok(Some(_))));
        fs::remove_file(dir.join("lib.so"))?;
        assert!(matches!(lookup(), Err(Failure::Corrupt)));
        fs::write(dir.join("unexpected"), b"wrong")?;
        assert!(matches!(lookup(), Err(Failure::Corrupt)));
        Ok(())
    }

    #[test]
    fn cleanup_failures_leave_a_retryable_retired_build() -> Result<(), Box<dyn Error>> {
        let root = tempfile::tempdir()?;
        let (plan, bytes) = crate::tests::fixture(b"first", false)?;
        for fail_sync in [true, false] {
            let dir = StagedBuild::extract(root.path(), plan.clone(), &bytes)?.publish()?;
            let committed = remove(root.path(), &plan)?;
            let retired = committed.retired.clone();
            assert!(!dir.exists());
            assert!(retired.exists());
            let result = committed.cleanup_with(
                |_| {
                    if fail_sync {
                        Err(io::Error::other("sync"))
                    } else {
                        Ok(())
                    }
                },
                |_| Err(io::Error::other("delete")),
            );
            assert_eq!(
                result.err().map(|e| e.to_string()).as_deref(),
                Some(if fail_sync { "sync" } else { "delete" })
            );
            assert!(matches!(
                VerifiedBuild::lookup_plan(root.path(), plan.clone()),
                Ok(None)
            ));
            remove(root.path(), &plan)?.cleanup()?;
            assert!(!retired.exists());
        }
        Ok(())
    }

    #[test]
    fn primary_and_rollback_each_protect_the_whole_build() -> Result<(), Box<dyn Error>> {
        let root = tempfile::tempdir()?;
        let (plan, bytes) = crate::tests::fixture(b"first", false)?;
        let dir = StagedBuild::extract(root.path(), plan.clone(), &bytes)?.publish()?;
        let primary = VerifiedBuild::open_plan(root.path(), plan.clone())?;
        let backup = VerifiedBuild::open_plan(root.path(), plan.clone())?;
        assert!(remove(root.path(), &plan).is_err());
        drop(primary);
        assert!(remove(root.path(), &plan).is_err());
        backup.verify()?;
        drop(backup);
        remove(root.path(), &plan)?.cleanup()?;
        assert!(!dir.exists());
        assert!(uninstall(root.path(), KernelKind::Mihomo).is_err());
        Ok(())
    }
}
