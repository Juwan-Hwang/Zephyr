//! The lock file has a stable name outside the removable build. Keep the shared
//! handle alive for as long as any candidate, primary, helper or rollback needs it.
use crate::{child_dir, invalid};
use std::{
    fs::{self, File},
    io,
    path::{Path, PathBuf},
};
use zephyr_kernel::{
    dist::InstallPlan, extension::pinned_plan, manifest::Sha256Hex, KernelKind, KernelVersion,
};

fn lock_file(home: &Path, digest: &Sha256Hex) -> io::Result<File> {
    let locks = child_dir(home, ".leases")?;
    let path = locks.join(digest.as_str());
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
    let file = lock_file(home, &plan.expected_sha256)?;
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

pub(super) fn sync_dir(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    File::open(path)?.sync_all()?;
    #[cfg(not(unix))]
    if !is_directory(path)? {
        return Err(invalid());
    }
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
    retire(root, plan.kind, &slot(plan), &plan.expected_sha256, false)
}

/// The publishing rename records the tag and archive together. Its parent
/// records the state, so there is no post-rename receipt write to interrupt.
pub(super) fn slot(plan: &InstallPlan) -> String {
    format!(
        "v{}_{}",
        plan.version.version,
        plan.expected_sha256.as_str()
    )
}

/// A local directory is evidence of a recoverable installation or interrupted
/// retirement only. It cannot issue a `BuildReceipt` or authorize any execution.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpdateSlot {
    kind: KernelKind,
    tag: String,
    digest: Sha256Hex,
    retired: bool,
}

impl UpdateSlot {
    fn parse(pin: &InstallPlan, name: &str, retired: bool) -> Option<Self> {
        let (tag, sha) = name.split_once('_')?;
        if tag.len() > 64 || sha.len() != 64 {
            return None;
        }
        let version = KernelVersion::parse_token(tag).ok()?;
        let digest = Sha256Hex::try_from(sha.to_owned()).ok()?;
        if !version.version.pre.is_empty()
            || !version.version.build.is_empty()
            || tag != format!("v{}", version.version)
            || sha != digest.as_str()
            || digest == pin.expected_sha256
        {
            return None;
        }
        Some(Self {
            kind: pin.kind,
            tag: tag.to_owned(),
            digest,
            retired,
        })
    }

    #[must_use]
    pub fn tag(&self) -> &str {
        &self.tag
    }

    #[must_use]
    pub fn archive_sha256(&self) -> &str {
        self.digest.as_str()
    }

    #[must_use]
    pub const fn retired(&self) -> bool {
        self.retired
    }

    pub fn uninstall(&self, root: &Path) -> io::Result<RetiredBuild> {
        let name = format!("{}_{}", self.tag, self.digest.as_str());
        retire(root, self.kind, &name, &self.digest, self.retired)
    }
}

/// Scan only dedicated storage, including old tags after upstream advances.
/// No network, file-content reads, process launches or display cache lookups.
pub fn recover_updates(root: &Path, kind: KernelKind) -> io::Result<Vec<UpdateSlot>> {
    let pin = pinned_plan(kind).map_err(io::Error::other)?;
    let home = root.join(kind.id());
    let mut found = Vec::new();
    if !is_directory(&home)? {
        return Ok(found);
    }
    for (directory, retired) in [("versions", false), (".retired", true)] {
        let parent = home.join(directory);
        if !is_directory(&parent)? {
            continue;
        }
        for item in fs::read_dir(parent)? {
            let entry = item?;
            if entry.file_type()?.is_dir() {
                if let Some(update) = entry
                    .file_name()
                    .to_str()
                    .and_then(|name| UpdateSlot::parse(&pin, name, retired))
                {
                    found.push(update);
                }
            }
        }
    }
    found.sort_by(|a, b| {
        (&a.tag, a.archive_sha256(), a.retired).cmp(&(&b.tag, b.archive_sha256(), b.retired))
    });
    Ok(found)
}

fn retire(
    root: &Path,
    kind: KernelKind,
    name: &str,
    digest: &Sha256Hex,
    cleanup_only: bool,
) -> io::Result<RetiredBuild> {
    let home = root.join(kind.id());
    let versions = home.join("versions");
    let target = versions.join(name);
    for dir in [&home, &versions] {
        if !dir.symlink_metadata()?.is_dir() {
            return Err(invalid());
        }
    }
    let file = lock_file(&home, digest)?;
    file.try_lock()?;
    let exclusive = Lease(file);
    // Retired names are never executable. Leave their cleanup available even
    // if a newer installation now owns the same digest. Both locks are try-only.
    if !cleanup_only {
        if let Some(store) = crate::recovery::Store::existing(root)? {
            store.permits_removal(digest)?;
        }
    }
    let retired = child_dir(&home, ".retired")?.join(name);
    if !cleanup_only && is_directory(&target)? {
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
    fn rollback_pins_survive_restart_and_release_only_after_retirement(
    ) -> Result<(), Box<dyn Error>> {
        use crate::recovery::{SealedSnapshot, Store};
        use zephyr_kernel::recovery::{Change, Journal, Run, Snapshot};
        let root = tempfile::tempdir()?;
        let home = root.path();
        let install = |lib: &[u8]| -> Result<_, Box<dyn Error>> {
            let (plan, bytes) = crate::tests::fixture(lib, false)?;
            StagedBuild::extract(home, plan.clone(), &bytes)?.publish()?;
            Ok(VerifiedBuild::open_plan(home, plan)?)
        };
        let installed = install(b"old")?;
        let alias = home.join("child");
        std::fs::create_dir(&alias)?;
        let old = VerifiedBuild::open_plan(&alias.join(".."), installed.plan.clone())?;
        drop(installed);
        let target = install(b"new")?;
        let other = install(b"unrelated")?.receipt();
        let snapshot = |n: u8| Snapshot {
            id: [n; 16],
            run: Run {
                session: [2; 16],
                instance: u64::from(n),
                apply: 0,
            },
        };
        let base = Some(snapshot(1));
        let change = Change {
            operation: 2,
            target: snapshot(2),
        };
        let seal = |n: u8| SealedSnapshot::seal(&[1; 32], snapshot(n).id, vec![n]);
        let pair = [seal(1)?.pin(&old)?, seal(2)?.pin(&target)?];
        let builds = [old.receipt(), target.receipt()];
        drop((old, target));
        let assert_protected = || {
            for build in &builds {
                assert_eq!(
                    build.uninstall(home).err().map(|e| e.kind()),
                    Some(io::ErrorKind::WouldBlock)
                );
            }
        };
        assert_protected();
        let wrong = tempfile::tempdir()?;
        assert!(Store::acquire(wrong.path())?
            .reserve(&Journal::default(), change, base, &pair)
            .is_err());
        let mut store = Store::acquire(home)?;
        let prepared = store.reserve(&Journal::default(), change, base, &pair)?;
        drop((pair, store));
        assert_protected();
        other.uninstall(home)?.cleanup()?;
        let mut resumed = Store::acquire(home)?;
        let applying = resumed.update(&prepared, |j| j.apply(change, base))?;
        let stopped = resumed.update(&applying, Journal::stop)?;
        drop(resumed);
        assert_protected();
        Store::acquire(home)?.update(&stopped, Journal::start_after_stop)?;
        for build in builds {
            build.uninstall(home)?.cleanup()?;
        }
        Ok(())
    }

    #[test]
    fn interrupted_publication_can_be_found_and_retired_offline() -> Result<(), Box<dyn Error>> {
        let root = tempfile::tempdir()?;
        let kind = KernelKind::SingBox;
        let (mut plan, bytes) = crate::tests::fixture(b"library", false)?;
        plan.version = KernelVersion::parse_token("v1.14.11")?;
        let stage = || StagedBuild::extract(root.path(), plan.clone(), &bytes);
        assert!(stage()?
            .publish_with(|_| Err(io::Error::other("sync")))
            .is_err());
        let updates = recover_updates(root.path(), kind)?;
        let [update] = updates.as_slice() else {
            return Err("missing slot".into());
        };
        assert_eq!(update.tag(), "v1.14.11");
        assert_eq!(update.archive_sha256(), plan.expected_sha256.as_str());
        assert!(!update.retired());
        let running = VerifiedBuild::open_plan(root.path(), plan.clone())?;
        assert_eq!(
            update.uninstall(root.path()).err().map(|e| e.kind()),
            Some(io::ErrorKind::WouldBlock)
        );
        drop(running);
        let removed = update.uninstall(root.path())?;
        assert!(removed
            .cleanup_with(|_| Err(io::Error::other("sync")), |_| Ok(()))
            .is_err());
        let retry = recover_updates(root.path(), kind)?;
        let [old] = retry.as_slice() else {
            return Err("missing retirement".into());
        };
        assert!(old.retired());
        let new_dir = stage()?.publish()?;
        old.uninstall(root.path())?.cleanup()?;
        assert!(new_dir.is_dir());
        update.uninstall(root.path())?.cleanup()?;
        assert!(recover_updates(root.path(), kind)?.is_empty());
        Ok(())
    }

    #[test]
    fn update_discovery_never_authorizes_pin_or_arbitrary_names() -> Result<(), Box<dyn Error>> {
        let pin = pinned_plan(KernelKind::SingBox)?;
        assert!(UpdateSlot::parse(&pin, &slot(&pin), false).is_none());
        for tag in [
            "../v1.14.11",
            "v1.14",
            "1.14.11",
            "v1.14.11+data",
            "v1.14.11:bad",
        ] {
            assert!(UpdateSlot::parse(&pin, &format!("{tag}_{}", "b".repeat(64)), false).is_none());
        }
        assert!(UpdateSlot::parse(
            &pin,
            &format!("v1.14.11_{}", pin.expected_sha256.as_str()),
            false
        )
        .is_none());
        Ok(())
    }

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
        let lock = lock_file(&root.path().join(plan.kind.id()), &plan.expected_sha256)?;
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
    fn current_uninstall_never_claims_a_digest_only_development_directory(
    ) -> Result<(), Box<dyn Error>> {
        let root = tempfile::tempdir()?;
        let (plan, bytes) = crate::tests::fixture(b"first", false)?;
        let current = StagedBuild::extract(root.path(), plan.clone(), &bytes)?.publish()?;
        let old = current.with_file_name(plan.expected_sha256.as_str());
        fs::create_dir(&old)?;
        let marker = old.join("unverified");
        fs::write(&marker, b"old")?;
        let lease = acquire(&root.path().join(plan.kind.id()), &plan)?;
        assert!(remove(root.path(), &plan).is_err());
        assert!(current.exists());
        assert_eq!(fs::read(&marker)?, b"old");
        drop(lease);
        remove(root.path(), &plan)?.cleanup()?;
        assert!(!current.exists());
        assert!(recover_updates(root.path(), plan.kind)?.is_empty());
        assert!(matches!(
            VerifiedBuild::lookup_plan(root.path(), plan),
            Ok(None)
        ));
        assert_eq!(fs::read(&marker)?, b"old");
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
