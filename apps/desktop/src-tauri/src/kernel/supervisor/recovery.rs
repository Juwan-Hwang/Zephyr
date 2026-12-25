//! One blocking worker owns the journal from admission to a verified result.
//! A retired process, an authenticated snapshot and a conditional host commit
//! are all required. A successful check alone cannot yield a restored run.
use super::{
    native::NativeObservation, ManagedChild, ProcessOwner, ProcessRole, RunRef, Supervisor,
};
use serde::{Deserialize, Serialize};
use std::{io, path::Path, time::Duration};
use zephyr_kernel::{
    recovery::{Journal, Resume, Snapshot, Stage, Transition},
    KernelKind,
};
use zephyr_kernel_install::{
    recovery::{SealedSnapshot, Store},
    CheckedConfig, NativeAttachment, NativeImage, VerifiedBuild,
};

/// Private, authenticated metadata. The profile ID is never used as a path.
/// A native run cannot acquire a managed endpoint, controller or device.
#[derive(Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct NativeBinding {
    pub profile: String,
    pub source_revision: [u8; 32],
    pub intent_revision: u64,
}

impl NativeBinding {
    pub fn seal(
        &self,
        source: &NativeAttachment,
        checked: &CheckedConfig,
        key: &[u8; 32],
        id: [u8; 16],
    ) -> io::Result<SealedSnapshot> {
        source.seal_native(checked, key, id, &serde_json::to_vec(self)?)
    }
}

/// The lifecycle owner supplies real retirement and settings checks. Do not
/// infer retirement from a dead controller. On application restart reconcile
/// ownership of the previously recorded processes before returning success.
pub trait NativeHost {
    fn stopping(&self) -> bool;
    fn retire(&mut self, transition: &Transition) -> io::Result<()>;
    /// Reject a newer intent, changed source or a managed proxy/TUN obligation.
    fn authorize(&self, previous: &NativeBinding) -> io::Result<()>;
    /// Compare and restore only fields still owned by the failed transaction.
    fn commit(&mut self, previous: &NativeBinding) -> io::Result<()>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Failure {
    Stale,
    Stopped,
    StartFailed,
    RecoveryFailed,
    /// Disk state uncertain. Reopen and reconcile before any more writes.
    Frozen,
}

pub struct NativeRun {
    pub(crate) started_at: std::time::Instant,
    pub child: ManagedChild,
    pub owner: ProcessOwner,
    pub snapshot: Snapshot,
    pub binding: NativeBinding,
    pub evidence: NativeObservation,
}

pub struct Rollback<'a> {
    pub store: &'a mut Store,
    pub expected: &'a Journal,
    pub owner: ProcessOwner,
    pub supervisor: &'a Supervisor,
}

impl Rollback<'_> {
    /// Call from the blocking pool under outer lifecycle ownership. The host
    /// must revalidate intent and protection before requesting crash recovery.
    pub fn native(
        self,
        root: &Path,
        key: &[u8; 32],
        host: &mut impl NativeHost,
        crash_loop: bool,
    ) -> Result<NativeRun, Failure> {
        let Self {
            store,
            expected,
            owner,
            supervisor,
        } = self;
        let transition = expected.active().ok_or(Failure::Stale)?;
        let change = transition.change;
        let run = owner.run.durable().map_err(|_session| Failure::Stale)?;
        if owner.role != ProcessRole::Primary
            || owner.operation != change.operation
            || owner.run != RunRef::new(run.instance, 0)
            || store.read().map_err(|_io| Failure::Frozen)? != *expected
        {
            return Err(Failure::Stale);
        }
        if expected.resume() == Resume::Stopped {
            return Err(Failure::Stopped);
        }
        if host.stopping() {
            store
                .update(expected, Journal::stop)
                .map_err(|_io| Failure::Frozen)?;
            return Err(Failure::Stopped);
        }
        let next = match (expected.resume(), crash_loop) {
            (Resume::VerifyRestore(retired), false) => {
                let resume = expected
                    .resume_restore(change, retired, run)
                    .map_err(|_state| Failure::Stale)?;
                host.retire(transition).map_err(|_io| Failure::Frozen)?;
                resume
            }
            (Resume::RollBack | Resume::VerifyTarget, false) | (Resume::Normal, true) => expected
                .restore(change, run, crash_loop)
                .map_err(|_state| Failure::Stale)?,
            _ => return Err(Failure::Stale),
        };
        let claimed = store
            .update(expected, |_| Ok(next))
            .map_err(|_io| Failure::Frozen)?;
        let retired =
            matches!(transition.stage, Stage::Restoring(_)) || host.retire(transition).is_ok();
        let Some(previous) = transition.fallback else {
            return Err(if !retired || crash_loop {
                Failure::RecoveryFailed
            } else {
                Failure::StartFailed
            });
        };
        let snapshot = Snapshot { run, ..previous };
        let result = if retired && !host.stopping() {
            NativeImage::open(store, key, snapshot.id)
                .and_then(|image| supervisor.restore_native(image, root, owner, snapshot, host))
        } else {
            Err(io::ErrorKind::Interrupted.into())
        };
        if host.stopping() {
            store
                .update(&claimed, Journal::stop)
                .map_err(|_io| Failure::Frozen)?;
            return Err(Failure::Stopped);
        }
        let verified = result.as_ref().ok().map(|live| live.snapshot);
        store
            .update(&claimed, |j| j.finish_restore(change, run, verified))
            .map_err(|_io| Failure::Frozen)?;
        result.map_err(|_io| Failure::RecoveryFailed)
    }
}

impl Supervisor {
    fn restore_native(
        &self,
        image: NativeImage,
        root: &Path,
        owner: ProcessOwner,
        snapshot: Snapshot,
        host: &mut impl NativeHost,
    ) -> io::Result<NativeRun> {
        let binding: NativeBinding = serde_json::from_slice(image.context())?;
        host.authorize(&binding)?;
        let build = VerifiedBuild::open(root, KernelKind::SingBox)?;
        let (_, checked) = image.recheck(build, &|| !host.stopping())?;
        host.authorize(&binding)?;
        if host.stopping() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let child = self.monitored(checked, owner)?;
        let started_at = std::time::Instant::now();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        let evidence = tokio::runtime::Handle::current()
            .block_on(child.confirm_native(owner, deadline))
            .ok_or(io::ErrorKind::TimedOut)?;
        if host.stopping() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        host.commit(&binding)?;
        if child.try_wait()?.is_some() {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        Ok(NativeRun {
            started_at,
            child,
            owner,
            snapshot,
            binding,
            evidence,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zephyr_kernel::recovery::Change;

    #[derive(Default)]
    struct Host {
        retired: usize,
        stop_at: Option<usize>,
    }

    impl NativeHost for Host {
        fn stopping(&self) -> bool {
            Some(self.retired) == self.stop_at
        }
        fn retire(&mut self, _: &Transition) -> io::Result<()> {
            self.retired += 1;
            Ok(())
        }
        fn authorize(&self, _: &NativeBinding) -> io::Result<()> {
            panic!("invalid material reached authorization")
        }
        fn commit(&mut self, _: &NativeBinding) -> io::Result<()> {
            panic!("unexpected commit")
        }
    }

    #[test]
    fn stale_stop_and_corrupt_material_never_start_or_claim_success(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let (supervisor, mut exits) = Supervisor::channel();
        let change = Change {
            operation: 3,
            target: Snapshot {
                id: [2; 16],
                run: ProcessOwner::primary(2).run.durable()?,
            },
        };
        let previous = Snapshot {
            id: [1; 16],
            run: ProcessOwner::primary(1).run.durable()?,
        };
        let key = [9; 32];
        let damaged = |snapshot: Snapshot| SealedSnapshot::seal(&key, snapshot.id, vec![1]);
        for (base, stop_at, failure, resume) in [
            (None, None, Failure::StartFailed, Resume::Repair),
            (
                Some(previous),
                None,
                Failure::RecoveryFailed,
                Resume::Repair,
            ),
            (Some(previous), Some(0), Failure::Stopped, Resume::Stopped),
            (Some(previous), Some(1), Failure::Stopped, Resume::Stopped),
        ] {
            let root = tempfile::tempdir()?;
            let mut store = Store::acquire(root.path())?;
            let mut fresh = vec![damaged(change.target)?];
            if let Some(old) = base {
                fresh.push(damaged(old)?);
            }
            let pending = store.reserve(&store.read()?, change, base, &fresh)?;
            let applying = store.update(&pending, |j| j.apply(change, base))?;
            let mut host = Host {
                stop_at,
                ..Host::default()
            };
            let mut attempt = |expected: &Journal, owner: ProcessOwner| {
                Rollback {
                    store: &mut store,
                    expected,
                    owner,
                    supervisor: &supervisor,
                }
                .native(root.path(), &key, &mut host, false)
                .err()
            };
            let owner = ProcessOwner::primary(3);
            assert_eq!(attempt(&pending, owner), Some(Failure::Stale));
            assert_eq!(
                attempt(&applying, ProcessOwner::primary(4)),
                Some(Failure::Stale)
            );
            assert_eq!(attempt(&applying, owner), Some(failure));
            assert_eq!(attempt(&applying, owner), Some(Failure::Stale));
            assert_eq!(host.retired, usize::from(stop_at != Some(0)));
            assert_eq!(store.read()?.resume(), resume);
            assert!(exits.try_recv().is_err());
        }
        Ok(())
    }
}
