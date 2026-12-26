//! Only an admitted launch may expose persistent fake addresses. The active
//! database never participates in self-check and lives outside both the
//! disposable candidate and the removable version directory.
mod guard;
mod history;
pub use history::bundled::{BundledPool, BundledWriter};
pub(crate) use guard::CacheGuard;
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
    sync::{Arc, Weak},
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
        Ok((hash, Self::from_bytes(bytes)?))
    }

    fn from_bytes([a, b, c, d, bits]: [u8; 5]) -> io::Result<Self> {
        if bits > 32 {
            return Err(invalid());
        }
        Ok(Self {
            start: u32::from_be_bytes([a, b, c, d]),
            bits,
        })
    }

    fn check(self, dir: &Path, reuse: Option<&str>) -> io::Result<()> {
        for item in std::fs::read_dir(dir)? {
            let leaf = item?.file_name();
            let name = leaf.to_str().ok_or_else(invalid)?;
            let prior = if name.starts_with("fakeip-") && name.ends_with(".db") {
                Self::parse(name)?.1
            } else if let Some(pool) = name
                .strip_prefix("transient-")
                .or_else(|| name.strip_prefix("bundled-"))
            {
                let mut bytes = [0; 5];
                hex::decode_to_slice(pool, &mut bytes).map_err(|_hex| invalid())?;
                Self::from_bytes(bytes)?
            } else {
                continue;
            };
            let common = (prior.start ^ self.start).leading_zeros();
            if Some(name) != reuse && common >= u32::from(prior.bits.min(self.bits)) {
                return Err(invalid());
            }
        }
        Ok(())
    }
}

/// Only the very same private database can retain the original assignments.
/// Clients keep addresses across switches, independently of profile names.
pub(super) fn compatible(home: &Path, bytes: [u8; 5], name: Option<&str>) -> io::Result<()> {
    let pool = Pool::from_bytes(bytes)?;
    if let Some(database) = name {
        if Pool::parse(database)?.1 != pool {
            return Err(invalid());
        }
    }
    history::check(home, pool, name)?;
    let dir = home.join(".fake-ip");
    match dir.symlink_metadata() {
        Ok(meta) if meta.is_dir() && !meta.is_symlink() => pool.check(&dir, name),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        _ => Err(invalid()),
    }
}

// Serialize the scan and publication across profiles, not the process lifetime.
fn allocating(dir: &Path) -> io::Result<RuntimeLease> {
    let file = create_or_open(&dir.join("allocation.lock"))?;
    file.try_lock()?;
    Ok(RuntimeLease(Some(Arc::new(file))))
}

/// The ordinary core owns a separate allocator. Even identical profile
/// bytes and DNS ports cannot transfer its assignments to an extension.
/// Share the allocation lock with both managed launch paths. No domain
/// names, profile identifiers or user data are retained in this marker.
pub fn record_bundled_pool(home: &Path, bytes: [u8; 5]) -> io::Result<()> {
    let pool = Pool::from_bytes(bytes)?;
    std::fs::create_dir_all(home)?;
    if !home.symlink_metadata()?.is_dir() {
        return Err(invalid());
    }
    #[cfg(unix)]
    let dir = &private_directory(home, ".fake-ip")?;
    #[cfg(windows)]
    let protected = crate::windows::PrivateDirectory::persistent(home, ".fake-ip")?;
    #[cfg(windows)]
    let dir = protected.path();
    let _guard = allocating(dir)?;
    pool.check(dir, None)?;
    history::bundled(home, pool, bytes)
}

// A transient allocator cannot be recovered. Preserve only its range, never
// domain data, and refuse any overlapping allocator on a later launch.
pub(super) fn start_transient<T>(
    home: &Path,
    bytes: [u8; 5],
    spawn: impl FnOnce() -> io::Result<T>,
) -> io::Result<T> {
    use crate::private::{identity, open_private};
    #[cfg(unix)]
    let dir = &private_directory(home, ".fake-ip")?;
    #[cfg(windows)]
    let protected = crate::windows::PrivateDirectory::persistent(home, ".fake-ip")?;
    #[cfg(windows)]
    let dir = protected.path();
    // The allocation lock spans publication and process creation. A panic,
    // lost reply or immediate child exit must retain the published range.
    let _guard = allocating(dir)?;
    super::require_cache(compatible(home, bytes, None))?;
    let path = dir.join(format!("transient-{}", hex::encode(bytes)));
    crate::write_new_private_file(&path, &[])?;
    let marker = open_private(&path)?;
    #[cfg(unix)]
    File::open(dir)?.sync_all()?;
    match spawn() {
        Ok(child) => Ok(child),
        Err(error) => {
            // Command::spawn returned no child. Never remove a replacement.
            if identity(&marker)? == identity(&open_private(&path)?)? {
                drop(marker);
                std::fs::remove_file(path)?;
                #[cfg(unix)]
                File::open(dir)?.sync_all()?;
            }
            Err(error)
        }
    }
}

// Hold the inode across readiness and HUP. The exclusive writer lease is
// separate so a stale signal plan cannot retain it after the process exits.
pub(super) struct Binding {
    #[cfg(windows)]
    _directory: crate::windows::PrivateDirectory,
    database: File,
    writer: Weak<File>,
    path: PathBuf,
    link: PathBuf,
}

impl Binding {
    pub(super) fn attach(home: &Path, work: &Path, name: &str) -> io::Result<(Self, RuntimeLease)> {
        let (hash, range) = Pool::parse(name)?;
        #[cfg(unix)]
        let dir = &private_directory(home, ".fake-ip")?;
        #[cfg(windows)]
        let protected = crate::windows::PrivateDirectory::persistent(home, ".fake-ip")?;
        #[cfg(windows)]
        let dir = protected.path();
        let lock = create_or_open(&dir.join(format!("{hash}.lock")))?;
        lock.try_lock()?;
        // A concurrent fork can retain a copy of this file description
        // until exec. Unlock explicitly even on a rejected pool or mount.
        let handle = Arc::new(lock);
        let writer = Arc::downgrade(&handle);
        let lease = RuntimeLease(Some(handle));
        let _guard = allocating(dir)?;
        history::check(home, range, Some(name))?;
        range.check(dir, Some(name))?;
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
            writer,
            path,
            link,
        };
        history::bind(home, name)?;
        binding.verify()?;
        Ok((binding, lease))
    }

    pub(super) fn spawn<T>(&self, create: impl FnOnce() -> io::Result<T>) -> io::Result<T> {
        let handle = self.writer.upgrade().ok_or_else(invalid)?;
        let (home, name) = self.location()?;
        let child = history::spawn(home, name, create);
        drop(handle);
        child
    }

    pub(super) fn finish(&self, lease: &RuntimeLease) -> io::Result<()> {
        // A delayed exit may still retain the database and the candidate.
        // Only this binding's original lease can close its active record.
        let owner = lease.0.as_ref().ok_or_else(invalid)?;
        if !self.writer.ptr_eq(&Arc::downgrade(owner)) {
            return Err(invalid());
        }
        let (home, name) = self.location()?;
        history::finish(home, name)
    }

    pub(super) fn verify(&self) -> io::Result<()> {
        let (home, name) = self.location()?;
        history::verify(home, name)
    }

    fn location(&self) -> io::Result<(&Path, &str)> {
        #[cfg(windows)]
        hardlink::verify(&self.database, &self.path, &self.link)?;
        #[cfg(unix)]
        if fs::read_link(&self.link)? != self.path
            || identity(&self.database)? != identity(&open_private(&self.path)?)?
        {
            return Err(invalid());
        }
        let home = self
            .path
            .parent()
            .and_then(Path::parent)
            .ok_or_else(invalid)?;
        let name = self
            .path
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(invalid)?;
        Ok((home, name))
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt as _};

    fn transient(home: &Path, bytes: [u8; 5]) -> io::Result<()> {
        start_transient(home, bytes, || Ok(()))
    }

    #[test]
    fn earlier_per_kernel_ranges_block_both_installation_allocators() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let previous = root.path().join(zephyr_kernel::KernelKind::SingBox.id());
        fs::create_dir(&previous)?;
        let pool = [198, 18, 0, 1, 16];
        transient(&previous, pool)?;
        assert!(record_bundled_pool(root.path(), pool).is_err());
        assert!(super::compatible(root.path(), pool, None).is_err());
        let name = format!("fakeip-{}-c613000110.db", "b".repeat(64));
        let work = tempfile::tempdir_in(&previous)?;
        drop(Binding::attach(&previous, work.path(), &name)?);
        fs::remove_dir_all(previous.join(".fake-ip"))?;
        let persistent = [198, 19, 0, 1, 16];
        assert!(record_bundled_pool(root.path(), persistent).is_err());
        assert!(super::compatible(root.path(), persistent, Some(&name)).is_err());
        super::compatible(root.path(), [198, 20, 0, 1, 16], None)
    }

    #[test]
    fn failed_spawn_releases_only_its_own_range() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let home = root.path();
        let bytes = [198, 18, 0, 1, 16];
        let result = start_transient(home, bytes, || {
            assert!(super::compatible(home, bytes, None).is_err());
            std::process::Command::new(home.join("missing")).spawn()
        });
        assert!(result.is_err());
        super::compatible(home, bytes, None)?;
        let mut child = start_transient(home, bytes, || {
            std::process::Command::new("/bin/false").spawn()
        })?;
        assert!(!child.wait()?.success());
        assert!(super::compatible(home, bytes, None).is_err());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn failed_spawn_preserves_a_replaced_marker() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let home = root.path();
        let bytes = [198, 18, 0, 1, 16];
        let marker = home.join(".fake-ip/transient-c612000110");
        let result = start_transient(home, bytes, || -> io::Result<()> {
            fs::remove_file(&marker)?;
            crate::write_new_private_file(&marker, b"other")?;
            Err(invalid())
        });
        assert!(result.is_err());
        assert_eq!(fs::read(marker)?, b"other");
        Ok(())
    }

    fn compatible(home: &Path, name: &str) -> io::Result<()> {
        let (_, pool) = Pool::parse(name)?;
        let [a, b, c, d] = pool.start.to_be_bytes();
        super::compatible(home, [a, b, c, d, pool.bits], Some(name))
    }

    #[test]
    fn independent_cores_never_reassign_each_others_addresses() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let home = root.path();
        let work = tempfile::tempdir_in(home)?;
        let original = [198, 18, 0, 1, 16];
        record_bundled_pool(home, original)?;
        record_bundled_pool(home, original)?;
        for bytes in [original, [198, 18, 128, 1, 17], [198, 19, 0, 1, 15]] {
            let name = format!("fakeip-{}-{}.db", "a".repeat(64), hex::encode(bytes));
            assert!(compatible(home, &name).is_err());
            assert!(Binding::attach(home, work.path(), &name).is_err());
            assert!(transient(home, bytes).is_err());
        }
        let managed = format!("fakeip-{}-c613000110.db", "b".repeat(64));
        drop(Binding::attach(home, work.path(), &managed)?);
        assert!(record_bundled_pool(home, [198, 19, 0, 1, 16]).is_err());
        transient(home, [198, 20, 0, 1, 16])?;
        assert!(record_bundled_pool(home, [198, 20, 0, 1, 17]).is_err());
        record_bundled_pool(home, original)
    }

    #[test]
    fn transient_allocations_cannot_be_reassigned_even_after_exit() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let home = root.path();
        let bytes = [198, 18, 0, 1, 16];
        let name = format!("fakeip-{}-c612000110.db", "a".repeat(64));
        super::compatible(home, bytes, None)?;
        compatible(home, &name)?;
        assert!(!home.join(".fake-ip").exists());
        transient(home, bytes)?;
        assert!(super::compatible(home, bytes, None).is_err());
        assert!(transient(home, bytes).is_err());
        assert!(compatible(home, &name).is_err());
        assert!(Binding::attach(home, home, &name).is_err());
        assert!(!home.join(".fake-ip").join(name).exists());
        transient(home, [198, 19, 0, 1, 16])
    }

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
        binding.spawn(|| std::fs::write(&binding.link, b"previous"))?;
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
        binding.finish(&lease)?;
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
    fn offline_mapping_must_match_the_last_clean_exit_including_in_place_changes() -> io::Result<()>
    {
        let root = tempfile::tempdir()?;
        let home = root.path();
        let name = format!("fakeip-{}-c612000110.db", "4".repeat(64));
        let first = tempfile::tempdir_in(home)?;
        let (binding, lease) = Binding::attach(home, first.path(), &name)?;
        assert!(binding.spawn(|| Err::<(), _>(invalid())).is_err());
        binding.spawn(|| fs::write(&binding.link, b"old"))?;
        binding.finish(&lease)?;
        drop(lease);
        let second = tempfile::tempdir_in(home)?;
        let (next, writer) = Binding::attach(home, second.path(), &name)?;
        next.spawn(|| fs::write(&next.link, b"new"))?;
        compatible(home, &name)?;
        assert!(binding.finish(&writer).is_err());
        assert!(binding.spawn(|| Ok(())).is_err());
        next.finish(&writer)?;
        drop(writer);
        for bytes in [b"".as_slice(), b"old", b"bad"] {
            fs::write(&next.path, bytes)?;
            assert!(compatible(home, &name).is_err());
            let work = tempfile::tempdir_in(home)?;
            assert!(Binding::attach(home, work.path(), &name).is_err());
            assert!(!work.path().join(&name).exists());
        }
        fs::write(&next.path, b"new")?;
        compatible(home, &name)?;
        let last = tempfile::tempdir_in(home)?;
        let (live, owner) = Binding::attach(home, last.path(), &name)?;
        live.spawn(|| Ok(()))?;
        // Crash before the checkpoint. Even unchanged bytes are inconclusive.
        drop(owner);
        assert!(compatible(home, &name).is_err());
        let work = tempfile::tempdir_in(home)?;
        assert!(Binding::attach(home, work.path(), &name).is_err());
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
        binding.spawn(|| fs::write(&binding.link, b"first"))?;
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
        assert!(compatible(home, &other).is_err());
        assert!(Binding::attach(home, next.path(), &other).is_err());
        assert!(transient(home, [198, 18, 0, 1, 16]).is_err());
        let disjoint = other.replace("c612", "c613");
        let (unrelated, _lock) = Binding::attach(home, next.path(), &disjoint)?;
        assert_eq!(unrelated.database.metadata()?.len(), 0);
        binding.finish(&lease)?;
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
