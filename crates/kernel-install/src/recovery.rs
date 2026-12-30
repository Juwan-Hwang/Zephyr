//! One writer per installation. Only bounded, typed metadata goes into the
//! journal. Hold this lease through reconciliation, never while preparing a
//! candidate. All methods are blocking and belong on the blocking pool.
mod bundled;
#[cfg(all(target_os = "linux", feature = "singbox"))]
pub use bundled::ProbeLaunch;
pub use bundled::{
    BundledCheck, BundledDelivery, BundledImage, BundledLaunch, BundledReplay, BundledRunFile,
    BundledSource, OrdinaryLaunch,
};
pub(crate) mod codec;
#[cfg(feature = "singbox")]
mod managed;
#[cfg(feature = "singbox")]
pub use managed::{ExtensionImage, ManagedImage, ManagedSource};
mod primary;
#[cfg(any(target_os = "macos", all(test, unix)))]
pub use primary::host_witness;
mod receipts;
#[cfg(feature = "singbox")]
pub(crate) use primary::helper_input;
pub(crate) use primary::primary_input;
mod retry;
mod scheduled;
mod snapshot;
use crate::{
    invalid,
    private::{create_or_open, identity, open_private},
    write_new_private_file,
};
pub use retry::{Limit, Retry, RetryRole};
pub use scheduled::ScheduledSource;
use sha2::{Digest as _, Sha256};
pub use snapshot::SealedSnapshot;
use std::{
    fs::{self, File},
    io::{self, Read as _},
    path::{Path, PathBuf},
};
use zephyr_kernel::recovery::{Change, Error, Journal, Snapshot};

const DIRECTORY: &str = ".recovery";
const LOCK: &str = "owner";
const RECORD: &str = "transition.v1";
const STOP: &str = "stop.v1";
const PENDING: &str = "pending";
const RECONCILE: &str = "reconcile";
const LIMIT: u64 = 16 * 1024;

// The protected archive references are part of the same atomic rename as
// their snapshots. No profile data, execution authority or path is recorded.
type References = Vec<([u8; 16], Vec<[u8; 32]>)>;

#[derive(serde::Serialize, serde::Deserialize)]
struct Record(
    Journal,
    References,
    #[serde(default)] Option<scheduled::Sealed>,
);

pub struct Store {
    owner: File,
    root: PathBuf,
    uncertain: bool,
    retired: std::collections::BTreeSet<[u8; 16]>,
    #[cfg(windows)]
    _directory: crate::windows::PrivateDirectory,
}

impl Drop for Store {
    fn drop(&mut self) {
        // The blocking worker has left the short admission section. Keep
        // the original lease so no new writer can race reference checks.
        if !self.uncertain {
            let _ = self.reap_retired();
        }
        let _ = self.owner.unlock();
    }
}

impl Store {
    /// Startup without any previous disruptive delivery needs no writes.
    pub fn existing(home: &Path) -> io::Result<Option<Self>> {
        match home.join(DIRECTORY).symlink_metadata() {
            Ok(_) => Self::acquire(home).map(Some),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// Called once before the desktop starts accepting new operations. An
    /// interrupted reservation has no effects to undo. Discard only that
    /// reservation, preserving the previous observation and any stop intent.
    /// Return the writer with its record so reconciliation cannot race removal.
    pub fn startup(home: &Path) -> io::Result<Option<(Self, Journal)>> {
        let Some(mut store) = Self::existing(home)? else {
            return Ok(None);
        };
        store.require_retired()?;
        let mut journal = store.reconcile_stop()?;
        let pending = if let zephyr_kernel::recovery::Resume::Discard(change) = journal.resume() {
            Some(change)
        } else {
            journal.pending_start()
        };
        if let Some(change) = pending {
            journal = store.update(&journal, |j| j.cancel(change))?;
        }
        store.collect_snapshots()?;
        Ok(Some((store, journal)))
    }

    /// User stop and application exit cannot wait behind a handoff writer.
    /// The empty marker conveys only a veto, never permission to launch.
    /// Ordinary installations with no disruptive operation write nothing.
    pub fn request_stop(home: &Path) -> io::Result<()> {
        match home.join(DIRECTORY).join(RECORD).symlink_metadata() {
            Ok(meta) if meta.is_file() => (),
            Ok(_) => return Err(invalid()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        }
        #[cfg(unix)]
        let root = crate::private::private_directory(home, DIRECTORY)?;
        #[cfg(windows)]
        let directory = crate::windows::PrivateDirectory::persistent(home, DIRECTORY)?;
        #[cfg(windows)]
        let root = directory.path();
        create_or_open(&root.join(STOP))?.sync_all()?;
        #[cfg(unix)]
        File::open(root)?.sync_all()?;
        Ok(())
    }

    /// A malformed marker or inaccessible directory cannot authorize a run.
    pub fn stop_requested(&self) -> io::Result<bool> {
        self.verify()?;
        match open_private(&self.root.join(STOP)) {
            Ok(file) if file.metadata()?.len() == 0 => Ok(true),
            Ok(_) => Err(invalid()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error),
        }
    }

    /// Fold a veto into the journal before deleting it. A crash on either
    /// side of the rename is safe. Only startup and an explicit admission
    /// may consume it, with the in-memory stop epoch still checked at apply.
    pub fn reconcile_stop(&mut self) -> io::Result<Journal> {
        let journal = self.read()?;
        if !self.stop_requested()? {
            return Ok(journal);
        }
        // A cancelled initial reservation leaves an empty Normal journal.
        // There is no extension to resurrect or explicit stop to consume.
        // Never discard the veto while a reservation or process still exists.
        let stopped = if journal.active().is_none()
            && journal.resume() == zephyr_kernel::recovery::Resume::Normal
        {
            self.require_retired()?;
            journal
        } else {
            self.update(&journal, Journal::stop)?
        };
        self.verify()?;
        fs::remove_file(self.root.join(STOP))?;
        #[cfg(unix)]
        File::open(&self.root)?.sync_all()?;
        Ok(stopped)
    }

    pub fn acquire(home: &Path) -> io::Result<Self> {
        #[cfg(unix)]
        let root = crate::private::private_directory(home, DIRECTORY)?;
        #[cfg(windows)]
        let directory = crate::windows::PrivateDirectory::persistent(home, DIRECTORY)?;
        #[cfg(windows)]
        let root = directory.path().to_owned();
        let owner = create_or_open(&root.join(LOCK))?;
        owner.try_lock()?;
        let store = Self {
            owner,
            root,
            uncertain: false,
            retired: std::collections::BTreeSet::new(),
            #[cfg(windows)]
            _directory: directory,
        };
        store.verify()?;
        primary::initialize(&store.root)?;
        Ok(store)
    }

    fn verify(&self) -> io::Result<()> {
        if identity(&self.owner)? != identity(&open_private(&self.root.join(LOCK))?)? {
            return Err(invalid());
        }
        Ok(())
    }

    /// Only a missing record is empty. A torn record, unrecognized field,
    /// stale copy from another slot or permission failure must block startup.
    pub fn read(&self) -> io::Result<Journal> {
        self.record().map(|record| record.0)
    }

    fn record(&self) -> io::Result<Record> {
        let Some(bytes) = self.read_slot(RECORD)? else {
            return Ok(Record(Journal::default(), Vec::new(), None));
        };
        let Record(journal, references, scheduled) =
            serde_json::from_slice(&bytes).map_err(|_malformed| invalid())?;
        let mut ids = journal.snapshot_ids();
        if references.len() != ids.len()
            || references
                .iter()
                .any(|(id, pins)| !ids.remove(id) || pins.len() > 2)
        {
            return Err(invalid());
        }
        Ok(Record(journal, references, scheduled))
    }

    /// Called with the exclusive archive lease. A missing record is empty,
    /// while an unreadable record blocks removal, including during repair.
    pub(crate) fn permits_removal(
        &self,
        digest: &zephyr_kernel::manifest::Sha256Hex,
    ) -> io::Result<()> {
        let mut archive = [0; 32];
        hex::decode_to_slice(digest.as_str(), &mut archive).map_err(|_hex| invalid())?;
        let Record(_, references, _) = self.record()?;
        if references.iter().any(|(_, pins)| pins.contains(&archive)) {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        Ok(())
    }

    /// Recheck the full expected record, including the stop flag. If syncing
    /// the directory fails after rename the result is ambiguous. The caller
    /// must reopen and reread before advancing. Do not assume the old state won.
    pub fn update(
        &mut self,
        expected: &Journal,
        advance: impl FnOnce(&Journal) -> Result<Journal, Error>,
    ) -> io::Result<Journal> {
        self.commit(expected, &[], PENDING, advance)
    }

    /// The file rename and journal rename cannot be atomic together. A
    /// failed or interrupted publication must retain the promoted images.
    pub fn publish_ordinary(
        &mut self,
        expected: &Journal,
        change: Change,
        stopping: &dyn Fn() -> bool,
        publish: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<()> {
        let released = expected
            .finish_publication(change)
            .map_err(io::Error::other)?;
        if self.uncertain || self.read()? != *expected {
            return Err(invalid());
        }
        if stopping() || self.stop_requested()? {
            return Err(io::ErrorKind::Interrupted.into());
        }
        publish()?;
        if stopping() || self.stop_requested()? {
            return Err(io::ErrorKind::Interrupted.into());
        }
        self.update(expected, |_| Ok(released))?;
        Ok(())
    }

    /// Consume exactly one reservation while the old process still owns the
    /// listeners. An admission error must not abandon the old observation.
    pub fn apply_reserved(
        &mut self,
        expected: &Journal,
        change: Change,
        base: Option<Snapshot>,
    ) -> io::Result<Journal> {
        if self.uncertain {
            return Err(invalid());
        }
        let applying = expected.apply(change, base).map_err(io::Error::other)?;
        let result = self.stop_requested().and_then(|stopping| {
            if stopping {
                return Err(io::ErrorKind::Interrupted.into());
            }
            self.update(expected, |_| Ok(applying.clone()))
        });
        match result {
            Ok(journal) => Ok(journal),
            Err(error) => self.resolve_admission(expected, change, applying, error),
        }
    }

    fn resolve_admission(
        &mut self,
        expected: &Journal,
        change: Change,
        applying: Journal,
        error: io::Error,
    ) -> io::Result<Journal> {
        // Keep the exclusive lease. Reopen and verify the writer identity
        // and the protected record. Never guess the outcome of a rename.
        let Record(current, references, scheduled) = self.record()?;
        if current == *expected {
            self.uncertain = false;
            // An unusable pending slot must not prevent cancellation.
            self.cancel_reserved(expected, change)?;
            return Err(error);
        }
        if !self.uncertain || current != applying {
            return Err(io::Error::other(Error::Stale));
        }
        // The rename won but durability was not confirmed. Republish the
        // same revision with a fresh sync before returning launch authority.
        let data = serde_json::to_vec(&(&applying, references, scheduled))
            .map_err(|_encoding| invalid())?;
        self.uncertain = false;
        if let Err(issue) = self.replace_at(RECORD, &data, RECONCILE) {
            self.uncertain = true;
            return Err(issue);
        }
        self.retired.extend(
            expected
                .snapshot_ids()
                .difference(&applying.snapshot_ids())
                .copied(),
        );
        Ok(applying)
    }

    pub fn cancel_reserved(&mut self, expected: &Journal, change: Change) -> io::Result<()> {
        self.commit(expected, &[], RECONCILE, |j| j.cancel(change))?;
        Ok(())
    }

    fn commit(
        &mut self,
        expected: &Journal,
        fresh: &[SealedSnapshot],
        temporary: &str,
        advance: impl FnOnce(&Journal) -> Result<Journal, Error>,
    ) -> io::Result<Journal> {
        let Record(current, mut references, prior) = self.record()?;
        if self.uncertain || current != *expected {
            return Err(io::Error::other(Error::Stale));
        }
        let next = advance(expected).map_err(io::Error::other)?;
        if Some(next.revision()) != expected.revision().checked_add(1) {
            return Err(invalid());
        }
        let keep = next.snapshot_ids();
        references.retain(|(id, _)| keep.contains(id));
        for item in fresh {
            references.push(item.references(self.root.parent().ok_or_else(invalid)?)?);
        }
        let scheduled = prior.filter(|pending| pending.retained(&next));
        let data =
            serde_json::to_vec(&(&next, references, scheduled)).map_err(|_encoding| invalid())?;
        if !fresh.is_empty() {
            self.reap_retired()?;
            self.require_capacity(expected, fresh)?;
        }
        self.publish_snapshots(expected, &next, fresh)?;
        self.replace_at(RECORD, &data, temporary)?;
        self.retired
            .extend(current.snapshot_ids().difference(&keep).copied());
        Ok(next)
    }

    fn read_slot(&self, name: &str) -> io::Result<Option<Vec<u8>>> {
        self.verify()?;
        let file = match open_private(&self.root.join(name)) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        let mut bytes = Vec::new();
        file.take(LIMIT + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > LIMIT {
            return Err(invalid());
        }
        let (sum, body) = bytes.split_at_checked(32).ok_or_else(invalid)?;
        if sum != checksum(name, body) {
            return Err(invalid());
        }
        Ok(Some(body.to_vec()))
    }

    fn replace(&mut self, name: &str, data: &[u8]) -> io::Result<()> {
        self.replace_at(name, data, PENDING)
    }

    fn replace_at(&mut self, name: &str, data: &[u8], temporary: &str) -> io::Result<()> {
        if self.uncertain || data.len() as u64 > LIMIT - 32 {
            return Err(invalid());
        }
        self.verify()?;
        let temp = self.root.join(temporary);
        // A crash before rename can leave only this uncommitted file. Never
        // promote it, even if its bytes happen to form a valid next record.
        match open_private(&temp) {
            Ok(file) => {
                drop(file);
                fs::remove_file(&temp)?;
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        let mut bytes = checksum(name, data).to_vec();
        bytes.extend_from_slice(data);
        write_new_private_file(&temp, &bytes)?;
        self.verify()?;
        let target = self.root.join(name);
        self.uncertain = true;
        #[cfg(unix)]
        {
            fs::rename(temp, target)?;
            File::open(&self.root)?.sync_all()?;
        }
        #[cfg(windows)]
        crate::windows::replace_synced(&temp, &target)?;
        self.uncertain = false;
        Ok(())
    }
}

fn checksum(name: &str, data: &[u8]) -> [u8; 32] {
    Sha256::new()
        .chain_update(name)
        .chain_update([0])
        .chain_update(data)
        .finalize()
        .into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use zephyr_kernel::recovery::{Observation, Resume, Run};

    const TARGET: Change = Change {
        operation: 12,
        target: Snapshot {
            id: [3; 16],
            run: Run {
                session: [4; 16],
                instance: 11,
                apply: 5,
            },
        },
    };

    fn material() -> io::Result<SealedSnapshot> {
        SealedSnapshot::seal(&[8; 32], TARGET.target.id, vec![1])
    }

    fn promote(store: &mut Store, change: Change) -> io::Result<Journal> {
        let now = std::time::Instant::now();
        let mut window = Observation::new(change, now);
        window
            .sample(change, now + std::time::Duration::from_secs(10), true)
            .map_err(io::Error::other)?;
        store.update(&store.read()?, |j| j.promote(&window))
    }

    #[test]
    fn ordinary_file_failure_and_stop_survive_a_restart() -> io::Result<()> {
        for stop in [false, true] {
            let dir = tempfile::tempdir()?;
            let home = dir.path();
            let mut store = Store::acquire(home)?;
            let reserved = store.reserve(&store.read()?, TARGET, None, &[material()?])?;
            let applying = store.apply_reserved(&reserved, TARGET, None)?;
            let observing = store.update(&applying, |j| j.verified(TARGET))?;
            let now = std::time::Instant::now();
            let mut window = Observation::new(TARGET, now);
            window
                .sample(TARGET, now + std::time::Duration::from_secs(10), true)
                .map_err(io::Error::other)?;
            let pending =
                store.update(&observing, |j| j.promote_ordinary(&window, TARGET.target))?;
            assert!(store
                .publish_ordinary(&observing, TARGET, &|| false, || unreachable!())
                .is_err());
            assert!(store
                .publish_ordinary(&pending, TARGET, &|| true, || unreachable!())
                .is_err());
            assert!(store
                .publish_ordinary(&pending, TARGET, &|| false, || Err(invalid()))
                .is_err());
            drop(store);
            let (mut store, reopened) = Store::startup(home)?.ok_or_else(invalid)?;
            assert_eq!(reopened, pending);
            assert_eq!(reopened.resume(), Resume::Repair);
            assert_eq!(store.read_snapshot(&[8; 32], TARGET.target.id)?, [1]);
            let publication = store.publish_ordinary(&reopened, TARGET, &|| false, || {
                if stop {
                    Store::request_stop(home)?;
                }
                Ok(())
            });
            assert_eq!(publication.is_ok(), !stop);
            drop(store);
            let (mut writer, final_record) = Store::startup(home)?.ok_or_else(invalid)?;
            assert_eq!(final_record.active().is_some(), stop);
            assert_eq!(
                final_record.resume(),
                if stop {
                    Resume::Stopped
                } else {
                    Resume::Normal
                }
            );
            if stop {
                writer.publish_ordinary(&final_record, TARGET, &|| false, || Ok(()))?;
                drop(writer);
                let (_, repaired) = Store::startup(home)?.ok_or_else(invalid)?;
                assert!(repaired.active().is_none());
                assert_eq!(repaired.resume(), Resume::Stopped);
            }
        }
        Ok(())
    }

    #[test]
    fn scheduled_save_follows_only_the_authorized_snapshot_and_latest_rename() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let home = dir.path();
        let mut store = Store::acquire(home)?;
        let reserved = store.reserve(&store.read()?, TARGET, None, &[material()?])?;
        let applying = store.apply_reserved(&reserved, TARGET, None)?;
        store.update(&applying, |j| j.verified(TARGET))?;
        let run = TARGET.target.run;
        let key = &[8; 32];
        let binding = [9; 32];
        let [a, b, c] = [[1; 32], [2; 32], [3; 32]];
        assert!(store.schedule_source(key, run, binding, a, a, b).is_err());
        let stable = promote(&mut store, TARGET)?;
        store.schedule_source(key, run, binding, a, a, b)?;
        drop(store);
        let (mut store, journal) = Store::startup(home)?.ok_or_else(invalid)?;
        assert_eq!(stable, journal);
        let partial = store
            .scheduled_source(key, TARGET.target.id)?
            .ok_or_else(invalid)?;
        assert!(partial.permits(binding, a) && partial.permits(binding, b));
        assert!(!partial.permits(binding, c) && !partial.permits(a, b));
        assert!(store.scheduled_source(&a, TARGET.target.id).is_err());
        assert!(store.scheduled_source(key, [0; 16])?.is_none());
        assert!(store.schedule_source(key, run, binding, a, c, b).is_err());
        store.schedule_source(key, run, binding, a, b, b)?;
        store.schedule_source(key, run, binding, a, b, c)?;
        store.schedule_source(key, run, binding, a, c, c)?;
        let next = Change {
            operation: 13,
            target: Snapshot {
                id: [5; 16],
                run: Run {
                    instance: 12,
                    ..run
                },
            },
        };
        let image = SealedSnapshot::seal(key, next.target.id, vec![2])?;
        let ready = store.reserve(&stable, next, Some(TARGET.target), &[image])?;
        store.apply_reserved(&ready, next, Some(TARGET.target))?;
        drop(store);
        let (mut store, applying) = Store::startup(home)?.ok_or_else(invalid)?;
        assert_eq!(applying.resume(), Resume::RollBack);
        let current = store
            .scheduled_source(key, TARGET.target.id)?
            .ok_or_else(invalid)?;
        assert!(current.permits(binding, c));
        assert!(!current.permits(binding, b));
        store.update(&applying, |j| j.verified(next))?;
        let promoted = promote(&mut store, next)?;
        assert!(store.record()?.2.is_none());
        assert!(store.schedule_source(key, run, binding, a, a, b).is_err());
        store.schedule_source(key, next.target.run, binding, c, c, a)?;
        Store::request_stop(home)?;
        assert!(store.scheduled_source(key, next.target.id).is_err());
        store.update(&promoted, Journal::stop)?;
        assert!(store.record()?.2.is_none());
        Ok(())
    }

    #[test]
    fn failed_admission_keeps_observation_and_allows_another_reservation() -> io::Result<()> {
        use std::time::{Duration, Instant};
        let dir = tempfile::tempdir()?;
        let mut store = Store::acquire(dir.path())?;
        let reserved = store.reserve(&store.read()?, TARGET, None, &[material()?])?;
        let applying = store.apply_reserved(&reserved, TARGET, None)?;
        let observing = store.update(&applying, |j| j.verified(TARGET))?;
        let next = Change {
            operation: 13,
            target: Snapshot {
                id: [5; 16],
                run: Run {
                    instance: 12,
                    ..TARGET.target.run
                },
            },
        };
        let image = SealedSnapshot::seal(&[8; 32], next.target.id, vec![2])?;
        for slot in [PENDING, STOP] {
            let prepared = store.reserve(
                &store.read()?,
                next,
                Some(TARGET.target),
                std::slice::from_ref(&image),
            )?;
            let obstruction = store.root.join(slot);
            fs::create_dir(&obstruction)?;
            assert!(store
                .apply_reserved(&prepared, next, Some(TARGET.target))
                .is_err());
            fs::remove_dir(obstruction)?;
            let current = store.read()?;
            assert_eq!(current.active(), observing.active());
            assert_eq!(current.resume(), Resume::VerifyTarget);
            assert_eq!(store.read_snapshot(&[8; 32], TARGET.target.id)?, [1]);
            assert!(store.read_snapshot(&[8; 32], next.target.id).is_err());
        }
        let now = Instant::now();
        let mut window = Observation::new(TARGET, now);
        window
            .sample(TARGET, now + Duration::from_secs(10), true)
            .map_err(io::Error::other)?;
        let stable = store.update(&store.read()?, |j| j.promote(&window))?;
        let prepared = store.reserve(&stable, next, Some(TARGET.target), &[image])?;
        let applied = store.apply_reserved(&prepared, next, Some(TARGET.target))?;
        assert_eq!(
            applied.active().and_then(|t| t.fallback),
            Some(TARGET.target)
        );
        Ok(())
    }

    #[test]
    fn ambiguous_rename_reopens_only_the_exact_prepared_or_applied_record() -> io::Result<()> {
        for renamed in [false, true] {
            let dir = tempfile::tempdir()?;
            let mut store = Store::acquire(dir.path())?;
            let reserved = store.reserve(&store.read()?, TARGET, None, &[material()?])?;
            let applying = reserved.apply(TARGET, None).map_err(io::Error::other)?;
            if renamed {
                store.update(&reserved, |_| Ok(applying.clone()))?;
            }
            // Inject the two outcomes at the rename / directory-sync boundary.
            store.uncertain = true;
            let result = store.resolve_admission(&reserved, TARGET, applying.clone(), invalid());
            if renamed {
                assert_eq!(result?, applying);
                assert_eq!(store.read()?, applying);
                assert!(store.apply_reserved(&reserved, TARGET, None).is_err());
                store.update(&applying, |j| j.verified(TARGET))?;
            } else {
                assert!(result.is_err());
                assert_eq!(store.read()?.resume(), Resume::Normal);
                store.reserve(&store.read()?, TARGET, None, &[material()?])?;
            }
        }
        Ok(())
    }

    #[test]
    fn cancelled_first_reservation_and_clean_exit_allow_ordinary_startup() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let mut store = Store::acquire(root.path())?;
        let reserved = store.reserve(&store.read()?, TARGET, None, &[material()?])?;
        let empty = store.update(&reserved, |j| j.cancel(TARGET))?;
        let live = primary_input(root.path())?;
        Store::request_stop(root.path())?;
        assert!(store.reconcile_stop().is_err());
        assert!(store.stop_requested()?);
        // This is a test-owned handle, never passed to a child. Do not
        // wait for unrelated concurrent forks to reach exec and close it.
        #[cfg(unix)]
        live.unlock()?;
        drop((store, live));
        for _ in 0..2 {
            let (writer, record) = Store::startup(root.path())?.ok_or_else(invalid)?;
            assert_eq!(record, empty);
            assert_eq!(record.resume(), Resume::Normal);
            assert!(!writer.stop_requested()?);
            let ordinary = primary_input(root.path())?;
            #[cfg(unix)]
            ordinary.unlock()?;
            drop(ordinary);
        }
        Ok(())
    }

    #[test]
    fn cancelled_explicit_restart_does_not_consume_the_stop() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let mut store = Store::acquire(root.path())?;
        let stopped = store.update(&Journal::default(), Journal::stop)?;
        let pending = store.reserve_after_stop(&stopped, TARGET, &material()?)?;
        assert_eq!(pending.resume(), Resume::Stopped);
        drop(store);
        let (mut reopened, journal) = Store::startup(root.path())?.ok_or_else(invalid)?;
        assert_eq!(journal.resume(), Resume::Stopped);
        assert_eq!(journal.pending_start(), None);
        assert!(journal.snapshot_ids().is_empty());
        let ready = reopened.reserve_after_stop(&journal, TARGET, &material()?)?;
        let applying = reopened.update(&ready, |j| j.apply(TARGET, None))?;
        assert_eq!(applying.resume(), Resume::RollBack);
        Ok(())
    }

    #[test]
    fn startup_discards_only_unapplied_work_and_respects_stop() -> io::Result<()> {
        for stopped in [false, true] {
            let dir = tempfile::tempdir()?;
            let home = dir.path();
            assert!(Store::startup(home)?.is_none());
            assert_eq!(fs::read_dir(home)?.count(), 0);
            let mut store = Store::acquire(home)?;
            let reserved = store.reserve(&store.read()?, TARGET, None, &[material()?])?;
            let applying = store.update(&reserved, |j| j.apply(TARGET, None))?;
            let observing = store.update(&applying, |j| j.verified(TARGET))?;
            let later = Change {
                operation: 13,
                target: Snapshot {
                    id: [5; 16],
                    run: Run {
                        instance: 12,
                        ..TARGET.target.run
                    },
                },
            };
            let next = SealedSnapshot::seal(&[8; 32], later.target.id, vec![2])?;
            let ready = store.reserve(&observing, later, Some(TARGET.target), &[next])?;
            if stopped {
                store.update(&ready, Journal::stop)?;
            }
            drop(store);
            let (lease, resumed) = Store::startup(home)?.ok_or_else(invalid)?;
            assert_eq!(resumed.active(), observing.active());
            assert_eq!(
                resumed.resume(),
                if stopped {
                    Resume::Stopped
                } else {
                    Resume::VerifyTarget
                }
            );
            assert_eq!(lease.read_snapshot(&[8; 32], TARGET.target.id)?, [1]);
            assert!(lease.read_snapshot(&[8; 32], later.target.id).is_err());
            assert!(Store::startup(home).is_err());
            drop(lease);
            assert_eq!(Store::startup(home)?.ok_or_else(invalid)?.1, resumed);
        }
        Ok(())
    }

    #[test]
    fn stop_during_exclusive_handoff_survives_a_late_commit_and_restart() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let home = dir.path();
        Store::request_stop(home)?;
        assert_eq!(fs::read_dir(home)?.count(), 0);
        let mut store = Store::acquire(home)?;
        let ready = store.reserve(&store.read()?, TARGET, None, &[material()?])?;
        let applying = store.update(&ready, |j| j.apply(TARGET, None))?;
        assert!(!store.stop_requested()?);
        Store::request_stop(home)?;
        assert!(store.stop_requested()?);
        Store::request_stop(home)?;
        let observed = store.update(&applying, |j| j.verified(TARGET))?;
        drop(store);
        let (mut writer, journal) = Store::startup(home)?.ok_or_else(invalid)?;
        assert_eq!(journal.resume(), Resume::Stopped);
        assert_eq!(journal.active(), observed.active());
        assert_eq!(writer.reconcile_stop()?, journal);
        assert!(!writer.root.join(STOP).exists());
        Store::request_stop(home)?;
        let repeated = writer.reconcile_stop()?;
        assert!(!writer.stop_requested()?);
        assert_eq!(repeated.resume(), Resume::Stopped);
        assert!(repeated.revision() > journal.revision());
        Ok(())
    }

    #[test]
    fn one_writer_and_no_resurrection_or_uncommitted_replay() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let home = dir.path();
        assert!(Store::existing(home)?.is_none());
        assert_eq!(fs::read_dir(home)?.count(), 0);
        let mut owner = Store::acquire(home)?;
        assert!(Store::acquire(home).is_err());
        let initial = owner.read()?;
        let prepared = owner.reserve(&initial, TARGET, None, &[material()?])?;
        let previous = fs::read(owner.root.join(RECORD))?;
        let applying = owner.update(&prepared, |j| j.apply(TARGET, None))?;
        write_new_private_file(&owner.root.join("pending"), &previous)?;
        drop(owner);
        let mut next = Store::existing(home)?.ok_or_else(invalid)?;
        assert_eq!(next.read()?, applying);
        assert!(next.update(&prepared, |j| j.apply(TARGET, None)).is_err());
        next.update(&applying, Journal::stop)?;
        assert!(next.update(&applying, |j| j.verified(TARGET)).is_err());
        assert_eq!(next.read()?.resume(), Resume::Stopped);
        assert!(!next.root.join("pending").exists());
        Ok(())
    }

    #[test]
    fn corrupt_or_misplaced_records_are_never_treated_as_a_fresh_start() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let mut store = Store::acquire(dir.path())?;
        store.reserve(&Journal::default(), TARGET, None, &[material()?])?;
        let path = store.root.join(RECORD);
        let mut bytes = fs::read(&path)?;
        bytes.pop();
        fs::write(&path, bytes)?;
        assert!(store.read().is_err());
        assert!(store.update(&Journal::default(), Journal::stop).is_err());
        store.replace("other.v1", &serde_json::to_vec(&Journal::default())?)?;
        fs::copy(store.root.join("other.v1"), &path)?;
        assert!(store.read().is_err());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn lock_replacement_links_and_loose_modes_revoke_write_authority() -> io::Result<()> {
        use std::os::unix::fs::{symlink, PermissionsExt as _};
        let dir = tempfile::tempdir()?;
        let mut store = Store::acquire(dir.path())?;
        let target = store.root.join(RECORD);
        symlink(store.root.join(LOCK), &target)?;
        assert!(store.update(&Journal::default(), Journal::stop).is_err());
        fs::remove_file(&target)?;
        store.update(&Journal::default(), Journal::stop)?;
        assert_eq!(target.metadata()?.permissions().mode() & 0o777, 0o600);
        fs::set_permissions(&target, fs::Permissions::from_mode(0o644))?;
        assert!(store.read().is_err());
        fs::remove_file(&target)?;
        fs::remove_file(store.root.join(LOCK))?;
        let _other = Store::acquire(dir.path())?;
        assert!(store.update(&Journal::default(), Journal::stop).is_err());
        Ok(())
    }
}
