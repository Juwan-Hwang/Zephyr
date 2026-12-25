//! The lock file has a stable name outside the removable build. Keep the shared
//! handle alive for as long as any candidate, primary, helper or rollback needs it.
use crate::{child_dir, invalid, private_workspace};
use std::{
    fs::{self, File},
    io,
    path::Path,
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

pub(super) fn acquire(home: &Path, plan: &InstallPlan) -> io::Result<File> {
    let file = lock_file(home, plan)?;
    file.try_lock_shared()?;
    Ok(file)
}

/// Retire exactly the pinned extension. No user path, arbitrary version or
/// bundled program can be supplied. A busy build remains entirely untouched.
pub fn uninstall(root: &Path, kind: KernelKind) -> io::Result<()> {
    let plan = pinned_plan(kind).map_err(io::Error::other)?;
    remove(root, &plan)
}

fn remove(root: &Path, plan: &InstallPlan) -> io::Result<()> {
    let home = root.join(plan.kind.id());
    let versions = home.join("versions");
    let target = versions.join(plan.expected_sha256.as_str());
    for dir in [&home, &versions, &target] {
        if !dir.symlink_metadata()?.is_dir() {
            return Err(invalid());
        }
    }
    let exclusive = lock_file(&home, plan)?;
    exclusive.try_lock()?;
    let retired = private_workspace(&home, ".retired-")?;
    fs::rename(&target, retired.path().join("build"))?;
    #[cfg(unix)]
    File::open(&versions)?.sync_all()?;
    drop(exclusive);
    retired.close()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{StagedBuild, VerifiedBuild};
    use std::error::Error;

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
        remove(root.path(), &plan)?;
        assert!(!dir.exists());
        assert!(uninstall(root.path(), KernelKind::Mihomo).is_err());
        Ok(())
    }
}
