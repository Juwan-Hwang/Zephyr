//! The journal rename publishes a set of immutable files together. A crash
//! before that point leaves only unreferenced ciphertext, never a new intent.
use super::{invalid, open_private, write_new_private_file, Store};
use aes_gcm::{aead::Generate as _, AeadInOut as _, Aes256Gcm, KeyInit as _, Nonce};
use std::{
    fs,
    io::{self, Read as _},
    path::Path,
};
use zephyr_kernel::recovery::{Change, Journal, Snapshot};

const PREFIX: &str = "snapshot.v1-";
// Both dependency batches (32 + 128 MiB), three documents (48 MiB),
// four metadata fields (4 MiB) and bounded managed record framing.
const MAX_BYTES: u64 = 216 * 1024 * 1024;
// At most three previous references plus two newly sealed images.
// Leave room for one interrupted write, never grow without bound.
const MAX_IMAGES: usize = 6;
const NONCE: usize = 12;
const OVERHEAD: u64 = 16 + NONCE as u64;

fn filename(id: [u8; 16]) -> String {
    format!("{PREFIX}{}", hex::encode(id))
}

/// Seal on a worker before entering admission. The host supplies its durable
/// profile key. The authenticated name includes the format and random ID. A
/// restore of the same material in a fresh process does not change either.
pub struct SealedSnapshot {
    id: [u8; 16],
    bytes: Vec<u8>,
    builds: Vec<BuildPin>,
}

struct BuildPin {
    root: fs::File,
    digest: [u8; 32],
    _lease: crate::lease::Lease,
}

pub(super) fn open_root(path: &Path) -> io::Result<fs::File> {
    #[cfg(unix)]
    {
        use rustix::fs::{open, Mode, OFlags};
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        Ok(open(path, flags, Mode::empty())?.into())
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
            FILE_SHARE_READ, FILE_SHARE_WRITE,
        };
        fs::File::options()
            .access_mode(FILE_READ_ATTRIBUTES)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)
    }
}

#[cfg(unix)]
pub(super) use crate::private::identity as directory_id;
#[cfg(windows)]
pub(super) use crate::windows::directory_identity as directory_id;

pub(super) fn encrypt(key: &[u8; 32], name: &str, mut bytes: Vec<u8>) -> io::Result<Vec<u8>> {
    let nonce = Nonce::try_generate().map_err(|_rng| invalid())?;
    bytes.reserve(16 + NONCE);
    Aes256Gcm::new(key.into())
        .encrypt_in_place(&nonce, name.as_bytes(), &mut bytes)
        .map_err(|_seal| invalid())?;
    bytes.extend_from_slice(&nonce);
    Ok(bytes)
}

pub(super) fn decrypt(key: &[u8; 32], name: &str, mut bytes: Vec<u8>) -> io::Result<Vec<u8>> {
    let end = bytes.len().checked_sub(NONCE).ok_or_else(invalid)?;
    let nonce: Nonce<_> = bytes
        .get(end..)
        .ok_or_else(invalid)?
        .try_into()
        .map_err(|_size| invalid())?;
    bytes.truncate(end);
    Aes256Gcm::new(key.into())
        .decrypt_in_place(&nonce, name.as_bytes(), &mut bytes)
        .map_err(|_authentication| invalid())?;
    Ok(bytes)
}

impl SealedSnapshot {
    pub fn seal(key: &[u8; 32], id: [u8; 16], bytes: Vec<u8>) -> io::Result<Self> {
        if bytes.is_empty() || bytes.len() as u64 > MAX_BYTES {
            return Err(invalid());
        }
        Ok(Self {
            id,
            bytes: encrypt(key, &filename(id), bytes)?,
            builds: Vec::new(),
        })
    }

    /// Keep a shared lease until the journal has acquired the reference.
    /// A locally discovered slot alone cannot register a build.
    pub(crate) fn pin(mut self, build: &crate::VerifiedBuild) -> io::Result<Self> {
        let home = build
            .dir
            .parent()
            .and_then(Path::parent)
            .ok_or_else(invalid)?;
        let root = open_root(home.parent().ok_or_else(invalid)?)?;
        let mut digest = [0; 32];
        hex::decode_to_slice(build.plan.expected_sha256.as_str(), &mut digest)
            .map_err(|_hex| invalid())?;
        if self.builds.len() >= 2 || self.builds.iter().any(|pin| pin.digest == digest) {
            return Err(invalid());
        }
        self.builds.push(BuildPin {
            root,
            digest,
            _lease: crate::lease::acquire(home, &build.plan)?,
        });
        Ok(self)
    }

    pub(super) fn references(&self, root: &Path) -> io::Result<([u8; 16], Vec<[u8; 32]>)> {
        if !self.builds.is_empty() {
            let expected = directory_id(&open_root(root)?)?;
            for pin in &self.builds {
                if directory_id(&pin.root)? != expected {
                    return Err(invalid());
                }
            }
        }
        Ok((self.id, self.builds.iter().map(|pin| pin.digest).collect()))
    }
}

fn snapshot_id(name: &std::ffi::OsStr) -> Option<[u8; 16]> {
    let suffix = name.to_str()?.strip_prefix(PREFIX)?;
    let mut id = [0; 16];
    hex::decode_to_slice(suffix, &mut id).ok()?;
    (hex::encode(id) == suffix).then_some(id)
}

impl Store {
    /// No directory scan on cancellation or promotion. Normal cleanup
    /// visits just the retired IDs on the blocking worker, before releasing
    /// the writer or starting another large reservation. A later startup
    /// can recover leftovers from an interrupted or failed unlink.
    pub(super) fn reap_retired(&mut self) -> io::Result<()> {
        if self.retired.is_empty() {
            return Ok(());
        }
        if self.uncertain {
            return Err(invalid());
        }
        let keep = self.read()?.snapshot_ids();
        for &id in &self.retired {
            if keep.contains(&id) {
                continue;
            }
            self.verify()?;
            let path = self.root.join(filename(id));
            match open_private(&path) {
                Ok(file) => drop(file),
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            }
            fs::remove_file(path)?;
        }
        self.retired.clear();
        Ok(())
    }

    /// Account for unreferenced files left behind by interrupted writes.
    /// File count and a per-file ceiling bound aggregate storage together.
    fn image_count(&self) -> io::Result<usize> {
        let mut count = 0;
        for item in fs::read_dir(&self.root)? {
            let entry = item?;
            if snapshot_id(&entry.file_name()).is_some() {
                count += 1;
                if entry.metadata()?.len() > MAX_BYTES + OVERHEAD {
                    return Err(invalid());
                }
            }
        }
        Ok(count)
    }

    /// Only the blocking reservation worker runs this pass, before admission.
    /// Bound the number of batches by the original backlog. Each collection
    /// reads the latest protected references under the same writer lease.
    pub(super) fn require_capacity(
        &mut self,
        expected: &Journal,
        fresh: &[SealedSnapshot],
    ) -> io::Result<()> {
        let limit = MAX_IMAGES.checked_sub(fresh.len()).ok_or_else(invalid)?;
        let count = self.image_count()?;
        if count <= limit {
            return Ok(());
        }
        for _ in 0..count.div_ceil(MAX_IMAGES) {
            if self.collect_snapshots()? < MAX_IMAGES {
                break;
            }
        }
        if self.read()? != *expected {
            return Err(invalid());
        }
        if self.image_count()? > limit {
            return Err(io::ErrorKind::StorageFull.into());
        }
        Ok(())
    }

    /// Supply exactly the newly referenced material, including the base when
    /// leaving an unjournaled run. An existing snapshot cannot be replaced.
    pub fn reserve(
        &mut self,
        expected: &Journal,
        change: Change,
        base: Option<Snapshot>,
        fresh: &[SealedSnapshot],
    ) -> io::Result<Journal> {
        self.commit(expected, fresh, super::PENDING, |j| j.prepare(change, base))
    }

    /// Only for an explicitly requested new start after verifying retirement.
    pub fn reserve_after_stop(
        &mut self,
        expected: &Journal,
        change: Change,
        fresh: &SealedSnapshot,
    ) -> io::Result<Journal> {
        self.commit(expected, std::slice::from_ref(fresh), super::PENDING, |j| {
            j.prepare_after_stop(change)
        })
    }

    pub(super) fn publish_snapshots(
        &self,
        before: &Journal,
        after: &Journal,
        fresh: &[SealedSnapshot],
    ) -> io::Result<()> {
        let mut needed = after.snapshot_ids();
        let current = before.snapshot_ids();
        needed.retain(|id| !current.contains(id));
        if needed.len() != fresh.len() || !fresh.iter().all(|item| needed.remove(&item.id)) {
            return Err(invalid());
        }
        for item in fresh {
            self.verify()?;
            let path = self.root.join(filename(item.id));
            write_new_private_file(&path, &item.bytes)?;
            if open_private(&path)?.metadata()?.len() != item.bytes.len() as u64 {
                return Err(invalid());
            }
        }
        #[cfg(unix)]
        if !fresh.is_empty() {
            fs::File::open(&self.root)?.sync_all()?;
        }
        Ok(())
    }

    /// Pin the exact encrypted file before authenticating and replaying it.
    pub fn hold_snapshot(&self, id: [u8; 16]) -> io::Result<crate::AdmissionFiles> {
        if self.uncertain || !self.read()?.snapshot_ids().contains(&id) {
            return Err(invalid());
        }
        crate::AdmissionFiles::snapshot(&self.root, &filename(id))
    }

    /// Orphaned files are never recovery candidates, even if authentic.
    pub fn read_snapshot(&self, key: &[u8; 32], id: [u8; 16]) -> io::Result<Vec<u8>> {
        if self.uncertain || !self.read()?.snapshot_ids().contains(&id) {
            return Err(invalid());
        }
        let name = filename(id);
        let file = open_private(&self.root.join(&name))?;
        let len = file.metadata()?.len();
        if len <= OVERHEAD || len > MAX_BYTES + OVERHEAD {
            return Err(invalid());
        }
        let mut bytes = Vec::with_capacity(usize::try_from(len).map_err(|_size| invalid())?);
        file.take(len + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 != len {
            return Err(invalid());
        }
        decrypt(key, &name, bytes)
    }

    /// Only canonical names in our own namespace may be collected. Always
    /// consult the durable journal under the writer lease, never a UI snapshot.
    pub fn collect_snapshots(&mut self) -> io::Result<usize> {
        if self.uncertain {
            return Err(invalid());
        }
        let keep = self.read()?.snapshot_ids();
        let mut count = 0;
        for result in fs::read_dir(&self.root)? {
            let entry = result?;
            let Some(id) = snapshot_id(&entry.file_name()) else {
                continue;
            };
            if keep.contains(&id) {
                continue;
            }
            self.verify()?;
            drop(open_private(&entry.path())?);
            fs::remove_file(entry.path())?;
            count += 1;
            if count == MAX_IMAGES {
                break;
            }
        }
        Ok(count)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zephyr_kernel::recovery::{Resume, Run};

    const KEY: [u8; 32] = [2; 32];
    const DATA: &[u8] = b"\0private rule bytes and a controller credential\xff";

    fn snapshot(n: u8) -> Snapshot {
        Snapshot {
            id: [n; 16],
            run: Run {
                session: [1; 16],
                instance: u64::from(n),
                apply: 2,
            },
        }
    }

    fn sealed(s: Snapshot) -> io::Result<SealedSnapshot> {
        SealedSnapshot::seal(&KEY, s.id, DATA.to_vec())
    }

    #[test]
    fn installation_identity_follows_the_directory_and_rejects_another_root() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let other = tempfile::tempdir()?;
        let child = root.path().join("child");
        fs::create_dir(&child)?;
        let held = open_root(root.path())?;
        let id = directory_id(&held)?;
        assert_eq!(directory_id(&open_root(&root.path().canonicalize()?)?)?, id);
        assert_eq!(directory_id(&open_root(&child.join(".."))?)?, id);
        assert_ne!(directory_id(&open_root(other.path())?)?, id);
        Ok(())
    }

    #[test]
    fn backlog_is_collected_in_one_session_without_losing_either_generation() -> io::Result<()> {
        let home = tempfile::tempdir()?;
        let mut store = Store::acquire(home.path())?;
        let (a, b, c) = (snapshot(1), snapshot(2), snapshot(3));
        let change = Change {
            operation: 2,
            target: b,
        };
        let ready = store.reserve(&store.read()?, change, Some(a), &[sealed(a)?, sealed(b)?])?;
        let applying = store.apply_reserved(&ready, change, Some(a))?;
        let watching = store.update(&applying, |j| j.verified(change))?;
        for n in 10..28 {
            write_new_private_file(&store.root.join(filename([n; 16])), b"orphan")?;
        }
        assert_eq!(store.image_count()?, 20);
        let next = Change {
            operation: 3,
            target: c,
        };
        let reserved = store.reserve(&watching, next, Some(b), &[sealed(c)?])?;
        assert_eq!(store.image_count()?, 3);
        for image in [a, b, c] {
            assert_eq!(store.read_snapshot(&KEY, image.id)?, DATA);
        }
        store.cancel_reserved(&reserved, next)?;
        assert_eq!(store.read()?.active(), watching.active());
        Ok(())
    }

    #[test]
    fn cancellations_are_bounded_without_restart_and_keep_the_stable_image() -> io::Result<()> {
        let home = tempfile::tempdir()?;
        let mut store = Store::acquire(home.path())?;
        let a = snapshot(1);
        let b = snapshot(2);
        let change = Change {
            operation: 1,
            target: b,
        };
        let reserved = store.reserve(&store.read()?, change, Some(a), &[sealed(a)?, sealed(b)?])?;
        let applying = store.update(&reserved, |j| j.apply(change, Some(a)))?;
        let mut journal = store.update(&applying, |j| j.verified(change))?;
        for n in 3..=14 {
            let target = snapshot(n);
            let trial = Change {
                operation: u64::from(n),
                target,
            };
            let pending = store.reserve(&journal, trial, Some(b), &[sealed(target)?])?;
            journal = store.update(&pending, |j| j.cancel(trial))?;
            assert_eq!(store.read_snapshot(&KEY, a.id)?, DATA);
            assert_eq!(store.read_snapshot(&KEY, b.id)?, DATA);
            assert_eq!(
                fs::read_dir(&store.root)?
                    .flatten()
                    .filter(|entry| snapshot_id(&entry.file_name()).is_some())
                    .count(),
                3
            );
        }
        drop(store);
        let mut next = Store::acquire(home.path())?;
        assert_eq!(next.collect_snapshots()?, 0);
        assert_eq!(next.read_snapshot(&KEY, a.id)?, DATA);
        assert_eq!(next.read_snapshot(&KEY, b.id)?, DATA);
        Ok(())
    }

    #[test]
    fn interrupted_pair_is_invisible_and_never_overwritten() -> io::Result<()> {
        let home = tempfile::tempdir()?;
        let mut store = Store::acquire(home.path())?;
        let empty = store.read()?;
        let a = snapshot(1);
        let b = snapshot(2);
        let change = Change {
            operation: 7,
            target: b,
        };
        let base = Some(a);
        assert!(store.update(&empty, |j| j.prepare(change, base)).is_err());
        for pair in [
            vec![sealed(b)?],
            vec![sealed(b)?, sealed(b)?],
            vec![sealed(a)?, sealed(snapshot(3))?],
        ] {
            assert!(store.reserve(&empty, change, base, &pair).is_err());
        }
        assert_eq!(store.collect_snapshots()?, 0);
        let other = store.root.join("snapshot.v1-wrong-name");
        write_new_private_file(&other, b"unrelated")?;
        let path = store.root.join(filename(b.id));
        write_new_private_file(&path, b"torn")?;
        let pair = [sealed(a)?, sealed(b)?];
        assert!(store.reserve(&empty, change, base, &pair).is_err());
        assert_eq!(fs::read(&path)?, b"torn");
        drop(store);
        let mut resumed = Store::acquire(home.path())?;
        assert_eq!(resumed.read()?, empty);
        assert!(resumed.read_snapshot(&KEY, a.id).is_err());
        assert_eq!(resumed.collect_snapshots()?, 2);
        assert!(other.exists());
        let reserved = resumed.reserve(&empty, change, base, &pair)?;
        assert_eq!(resumed.collect_snapshots()?, 0);
        assert_eq!(resumed.read_snapshot(&KEY, a.id)?, DATA);
        resumed.update(&reserved, |j| j.cancel(change))?;
        assert_eq!(resumed.collect_snapshots()?, 2);
        Ok(())
    }

    #[test]
    fn recovery_authenticates_the_id_and_keeps_material_until_stop_cleanup() -> io::Result<()> {
        let home = tempfile::tempdir()?;
        let mut store = Store::acquire(home.path())?;
        let a = snapshot(1);
        let b = snapshot(2);
        let change = Change {
            operation: 7,
            target: b,
        };
        let pair = [sealed(a)?, sealed(b)?];
        let ready = store.reserve(&Journal::default(), change, Some(a), &pair)?;
        let applied = store.update(&ready, |j| j.apply(change, Some(a)))?;
        let path = store.root.join(filename(b.id));
        for file in [&path, &store.root.join(super::super::RECORD)] {
            assert!(!fs::read(file)?.windows(DATA.len()).any(|w| w == DATA));
        }
        drop(store);
        let mut resumed = Store::acquire(home.path())?;
        assert_eq!(resumed.read()?.resume(), Resume::RollBack);
        assert_eq!(resumed.read_snapshot(&KEY, b.id)?, DATA);
        assert!(resumed.read_snapshot(&[3; 32], b.id).is_err());
        fs::write(&path, &sealed(a)?.bytes)?;
        assert!(resumed.read_snapshot(&KEY, b.id).is_err());
        fs::write(&path, b"partial")?;
        assert!(resumed.read_snapshot(&KEY, b.id).is_err());
        assert_eq!(resumed.read_snapshot(&KEY, a.id)?, DATA);
        let stopped = resumed.update(&applied, Journal::stop)?;
        assert_eq!(resumed.collect_snapshots()?, 0);
        resumed.update(&stopped, Journal::start_after_stop)?;
        resumed.uncertain = true;
        assert!(resumed.collect_snapshots().is_err());
        drop(resumed);
        let mut fresh = Store::acquire(home.path())?;
        assert_eq!(fresh.collect_snapshots()?, 2);
        Ok(())
    }
}
