//! One blocking worker owns the journal from admission to a verified result.
//! A retired process, an authenticated snapshot and a conditional host commit
//! are all required. A successful check alone cannot yield a restored run.
#[cfg(any(target_os = "linux", windows, target_os = "macos"))]
pub mod managed;
use super::{
    native::NativeObservation,
    retry::{FallbackCheck, Standby},
    ManagedChild, ProcessOwner, ProcessRole, RunRef, Supervisor,
};
use serde::{Deserialize, Serialize};
use std::{io, path::Path, time::Duration};
use zephyr_kernel::{
    recovery::{Change, Journal, Resume, Snapshot, Stage, Transition},
    KernelKind,
};
use zephyr_kernel_install::{
    recovery::{SealedSnapshot, Store},
    AdmissionFiles, CheckedConfig, NativeAttachment, NativeImage, VerifiedBuild,
};

/// Private, authenticated metadata. The profile ID is never used as a path.
/// A native run cannot acquire a managed endpoint, controller or device.
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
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
        if checked.native_revision() != Some(self.source_revision) || self.profile.is_empty() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        source.seal_native(checked, key, id, &serde_json::to_vec(self)?)
    }
}

/// The lifecycle owner supplies real retirement and settings checks. Do not
/// infer retirement from a dead controller. On application restart reconcile
/// ownership of the previously recorded processes before returning success.
pub trait SessionHost<B = NativeBinding, R = NativeRun> {
    fn stopping(&self) -> bool;
    fn retire(&mut self, transition: &Transition) -> io::Result<()>;
    /// Reject a newer intent, changed source or unowned proxy/TUN state.
    fn authorize(&self, previous: &B) -> io::Result<()>;
    /// Compare and restore only fields still owned by the failed transaction.
    fn commit(&mut self, live: &R) -> io::Result<()>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Failure {
    /// The admission callback did not run. No retry was charged.
    Busy,
    Stale,
    Stopped,
    StartFailed,
    RecoveryFailed,
    /// Disk state uncertain. Reopen and reconcile before any more writes.
    Frozen,
}

impl ProcessOwner {
    /// Pin one rollback generation before retirement, whether launch fails
    /// immediately or the published target fails its stability window.
    pub(crate) fn rollback(change: Change) -> Result<Self, Failure> {
        let instance = change
            .target
            .run
            .instance
            .checked_add(zephyr_service::protocol::ROLLBACK_STEP)
            .ok_or(Failure::Frozen)?;
        Ok(Self {
            operation: change.operation,
            ..Self::primary(instance)
        })
    }
}

pub struct NativeRun {
    pub(crate) started_at: std::time::Instant,
    pub child: ManagedChild,
    pub owner: ProcessOwner,
    pub snapshot: Snapshot,
    pub binding: NativeBinding,
    pub evidence: NativeObservation,
}

/// The encrypted material and the launch receipt cannot be substituted
/// between reservation and delivery. The outer lifecycle owns the writer.
pub struct Candidate<B, D> {
    change: Change,
    owner: ProcessOwner,
    checked: D,
    binding: B,
    material: SealedSnapshot,
}

pub type NativeCandidate = Candidate<NativeBinding, CheckedConfig>;
pub type NativeApplying = Applying<NativeBinding, CheckedConfig>;

impl NativeCandidate {
    /// On the blocking pool before lifecycle admission. Bind the source once,
    /// with the receipt that will actually be handed to the supervisor.
    pub fn prepare(
        source: &NativeAttachment,
        checked: CheckedConfig,
        key: &[u8; 32],
        owner: ProcessOwner,
        binding: NativeBinding,
    ) -> io::Result<Self> {
        Self::prepare_with(owner, binding, checked, |metadata, receipt, id| {
            metadata.seal(source, receipt, key, id)
        })
    }
}

impl<B, D> Candidate<B, D> {
    pub(crate) fn prepare_with(
        owner: ProcessOwner,
        binding: B,
        checked: D,
        seal: impl FnOnce(&B, &D, [u8; 16]) -> io::Result<SealedSnapshot>,
    ) -> io::Result<Self> {
        if owner.role != ProcessRole::Primary || owner.run != RunRef::new(owner.run.instance, 0) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let target = Snapshot {
            id: uuid::Uuid::new_v4().into_bytes(),
            run: owner.run.durable().map_err(io::Error::other)?,
        };
        Self::prepare_with_target(owner, binding, checked, target, seal)
    }

    pub(crate) fn prepare_with_target(
        owner: ProcessOwner,
        binding: B,
        checked: D,
        target: Snapshot,
        seal: impl FnOnce(&B, &D, [u8; 16]) -> io::Result<SealedSnapshot>,
    ) -> io::Result<Self> {
        if owner.role != ProcessRole::Primary
            || owner.run != RunRef::new(owner.run.instance, 0)
            || target.run != owner.run.durable().map_err(io::Error::other)?
        {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let material = seal(&binding, &checked, target.id)?;
        Ok(Self {
            change: Change {
                operation: owner.operation,
                target,
            },
            owner,
            checked,
            binding,
            material,
        })
    }

    /// Performs large immutable writes before entering the short file section.
    /// Supply the base image only for a previously unjournaled process.
    pub fn reserve(
        mut self,
        store: &mut Store,
        current: &Journal,
        base: Option<Snapshot>,
        previous: Option<SealedSnapshot>,
    ) -> io::Result<Reservation<B, D>> {
        let expected =
            if current.resume() == Resume::Stopped && base.is_none() && previous.is_none() {
                // The snapshot is sealed by ID. Bind the actual launch
                // generation only once the previous writer is excluded.
                if let Some(retired) = current.active() {
                    let run = &mut self.change.target.run;
                    run.instance = retired
                        .next_launch_instance(*run)
                        .map_err(io::Error::other)?;
                    self.owner.run.instance = run.instance;
                }
                store.reserve_after_stop(current, self.change, &self.material)?
            } else {
                let mut fresh = Vec::from_iter(previous);
                fresh.push(self.material);
                store.reserve(current, self.change, base, &fresh)?
            };
        Ok(Reservation {
            expected,
            change: self.change,
            owner: self.owner,
            checked: self.checked,
            binding: self.binding,
            base,
        })
    }
}

pub struct Reservation<B, D> {
    expected: Journal,
    change: Change,
    owner: ProcessOwner,
    checked: D,
    binding: B,
    base: Option<Snapshot>,
}

pub(super) struct Admission {
    #[cfg(any(windows, target_os = "macos"))]
    pub(super) host: Option<super::privileged::Hosted>,
    pub(super) snapshot: AdmissionFiles,
    pub(super) launch: Option<zephyr_kernel_install::LaunchCheck>,
}

impl Admission {
    pub(super) fn confirm(&self) -> io::Result<()> {
        #[cfg(any(windows, target_os = "macos"))]
        if let Some(host) = &self.host {
            host.confirm(None)?;
        }
        self.confirm_files()
    }

    pub(super) fn confirm_files(&self) -> io::Result<()> {
        self.snapshot.confirm()?;
        self.launch
            .as_ref()
            .map_or(Ok(()), zephyr_kernel_install::LaunchCheck::confirm)
    }
}

impl<B, D> Reservation<B, D> {
    pub fn cancel(self, store: &mut Store) -> io::Result<()> {
        store.cancel_reserved(&self.expected, self.change)
    }

    /// Determine the actual stable fallback using exactly the same transition
    /// that admission will commit. In A → B → C the displaced B may still be
    /// unproven. Never substitute its image for the stable A.
    pub(crate) fn preflight_with(
        mut self,
        store: &mut Store,
        check: &FallbackCheck<'_>,
        checked: impl FnOnce(&mut D) -> io::Result<Option<zephyr_kernel_install::LaunchCheck>>,
    ) -> io::Result<Ready<B, D>> {
        let verify = || -> io::Result<(Admission, Option<Standby>)> {
            if store.stop_requested()? || store.read()? != self.expected {
                return Err(io::ErrorKind::Interrupted.into());
            }
            let next = self
                .expected
                .apply(self.change, self.base)
                .map_err(io::Error::other)?;
            let transition = next.active().ok_or(io::ErrorKind::InvalidData)?;
            let launch = checked(&mut self.checked)?;
            let target = self.change.target.id;
            let files = Admission {
                #[cfg(any(windows, target_os = "macos"))]
                host: None,
                snapshot: store.hold_snapshot(target)?,
                launch,
            };
            drop(store.read_snapshot(check.key, target)?);
            if check.source.map(|source| source.snapshot) != transition.fallback {
                return Err(io::ErrorKind::InvalidData.into());
            }
            let standby = transition
                .fallback
                .map(|old| {
                    let owner = ProcessOwner::rollback(self.change)
                        .map_err(|_overflow| io::ErrorKind::InvalidInput)?;
                    check.prepare(store, old, owner.run.instance)
                })
                .transpose()?;
            Ok((files, standby))
        };
        match verify() {
            Ok((files, standby)) => Ok(Ready {
                standby,
                files,
                pending: self,
            }),
            Err(error) => {
                self.cancel(store)?;
                Err(error)
            }
        }
    }
}

/// Only this state can cross into Applying. All hashing and offline checks
/// have finished, but replacement while waiting for admission is still fatal.
pub struct Ready<B, D> {
    standby: Option<Standby>,
    // The pending receipt owns its pins through spawn, even after Applying.
    files: Admission,
    pending: Reservation<B, D>,
}

impl<B, D> Ready<B, D> {
    pub fn cancel(self, store: &mut Store) -> io::Result<()> {
        drop(self.files);
        self.pending.cancel(store)
    }

    fn apply(
        self,
        store: &mut Store,
        retiring: Option<super::OwnedPid>,
    ) -> io::Result<Applying<B, D>> {
        if let Err(error) = self.files.confirm().and_then(|()| {
            self.standby
                .iter()
                .try_for_each(|old| old.confirm(retiring))?;
            #[cfg(any(windows, target_os = "macos"))]
            if let (Some(host), Some(old)) = (
                &self.files.host,
                self.standby.as_ref().and_then(Standby::host),
            ) {
                host.confirm(Some(old))?;
            }
            Ok(())
        }) {
            self.cancel(store)?;
            return Err(error);
        }
        let expected = store.apply_reserved(
            &self.pending.expected,
            self.pending.change,
            self.pending.base,
        )?;
        Ok(Applying {
            #[cfg(any(windows, target_os = "macos"))]
            host: self.files.host,
            standby: self.standby,
            expected,
            candidate: self.pending,
        })
    }
}

impl Reservation<NativeBinding, CheckedConfig> {
    pub(crate) fn preflight(
        self,
        store: &mut Store,
        check: &FallbackCheck<'_>,
    ) -> io::Result<Ready<NativeBinding, CheckedConfig>> {
        self.preflight_with(store, check, |receipt| {
            receipt.verify_for_admission().map(Some)
        })
    }
}

impl Ready<NativeBinding, CheckedConfig> {
    pub fn begin(
        self,
        store: &mut Store,
        retiring: Option<super::OwnedPid>,
    ) -> io::Result<NativeApplying> {
        self.apply(store, retiring)
    }
}

#[cfg(any(target_os = "linux", windows, target_os = "macos"))]
impl Reservation<super::bundled::Binding, super::bundled::Fallback> {
    pub(crate) fn preflight_bundled(
        self,
        store: &mut Store,
        retiring: Option<super::OwnedPid>,
        check: &FallbackCheck<'_>,
    ) -> io::Result<Ready<super::bundled::Binding, super::bundled::Standby>> {
        // Prepare the real fallback first. A same-kernel device switch must
        // share its run-file pin, not accept an unrelated draft or empty slot.
        let Ready {
            mut standby,
            files,
            pending,
        } = self.preflight_with(store, check, |_| Ok(None))?;
        let prepare = || {
            let previous = if pending.binding.device_switch() {
                let old = standby.as_mut().ok_or(io::ErrorKind::InvalidData)?;
                let plan = old.project_bundled(None)?;
                if retiring.is_none() || pending.base != Some(plan.binding.snapshot) {
                    return Err(io::ErrorKind::InvalidData.into());
                }
                Some(&*plan)
            } else {
                None
            };
            let active = || matches!(store.stop_requested(), Ok(false));
            let target = pending
                .checked
                .bind_with(store, check.key, &active, previous)?;
            if target.binding != pending.binding || !active() {
                return Err(io::ErrorKind::InvalidData.into());
            }
            #[cfg(any(windows, target_os = "macos"))]
            let target = {
                let mut staged = target;
                staged.reserve_host(check.root, pending.owner.run.instance)?;
                staged
            };
            target.admit(retiring)?;
            Ok(target)
        };
        match prepare() {
            Ok(checked) => Ok(Ready {
                standby,
                files,
                pending: Reservation {
                    expected: pending.expected,
                    change: pending.change,
                    owner: pending.owner,
                    checked,
                    binding: pending.binding,
                    base: pending.base,
                },
            }),
            Err(error) => {
                drop(files);
                drop(standby);
                store.cancel_reserved(&pending.expected, pending.change)?;
                Err(error)
            }
        }
    }
}

#[cfg(any(target_os = "linux", windows, target_os = "macos"))]
impl Ready<super::bundled::Binding, super::bundled::Standby> {
    pub(crate) fn begin(
        self,
        store: &mut Store,
        retiring: Option<super::OwnedPid>,
    ) -> io::Result<Applying<super::bundled::Binding, super::bundled::Standby>> {
        if let Err(error) = self.pending.checked.admit(retiring) {
            self.cancel(store)?;
            return Err(error);
        }
        self.apply(store, retiring)
    }
}

pub struct Applying<B, D> {
    #[cfg(any(windows, target_os = "macos"))]
    host: Option<super::privileged::Hosted>,
    standby: Option<Standby>,
    expected: Journal,
    candidate: Reservation<B, D>,
}

impl<B, D> Applying<B, D> {
    pub(crate) const fn take_standby(&mut self) -> Option<Standby> {
        self.standby.take()
    }

    #[must_use]
    pub const fn change(&self) -> Change {
        self.candidate.change
    }

    /// Any error after Applying is owned by this transaction. Reconcile the
    /// durable record before attempting another launch or allowing publication.
    fn launch_with<R, H: SessionHost<B, R>>(
        self,
        store: &mut Store,
        host: &mut H,
        protect: impl FnOnce(&B) -> io::Result<()>,
        start: impl FnOnce(D, B, ProcessOwner, Snapshot, &Store, &mut H) -> io::Result<R>,
    ) -> io::Result<R> {
        let change = self.change();
        let (live, expected) = self.launch_pending(store, host, protect, start)?;
        store.update(&expected, |j| j.verified(change))?;
        Ok(live)
    }

    /// Keep Applying until the caller commits the conditional settings edit.
    fn launch_pending<R, H: SessionHost<B, R>>(
        self,
        store: &mut Store,
        host: &mut H,
        protect: impl FnOnce(&B) -> io::Result<()>,
        start: impl FnOnce(D, B, ProcessOwner, Snapshot, &Store, &mut H) -> io::Result<R>,
    ) -> io::Result<(R, Journal)> {
        let Reservation {
            owner,
            checked,
            binding,
            change,
            ..
        } = self.candidate;
        if store.read()? != self.expected {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let transition = self.expected.active().ok_or(io::ErrorKind::InvalidData)?;
        let launch = || -> io::Result<R> {
            host.authorize(&binding)?;
            if host.stopping() || store.stop_requested()? {
                return Err(io::ErrorKind::Interrupted.into());
            }
            // Only a durable Applying may create a machine-wide block. From
            // here a failure belongs to rollback, never reservation cleanup.
            protect(&binding)?;
            if host.stopping() || store.stop_requested()? {
                return Err(io::ErrorKind::Interrupted.into());
            }
            host.retire(transition)?;
            if store.stop_requested()? {
                return Err(io::ErrorKind::Interrupted.into());
            }
            start(checked, binding, owner, change.target, store, host)
        };
        let result = launch();
        if host.stopping() || store.stop_requested()? {
            store.update(&self.expected, Journal::stop)?;
            return Err(io::ErrorKind::Interrupted.into());
        }
        Ok((result?, self.expected))
    }
}

impl NativeApplying {
    pub fn launch(
        self,
        store: &mut Store,
        supervisor: &Supervisor,
        host: &mut impl SessionHost,
    ) -> io::Result<NativeRun> {
        self.launch_with(
            store,
            host,
            |_| Ok(()),
            |checked, binding, owner, target, _store, lifecycle| {
                supervisor.start_native(checked, binding, owner, target, lifecycle)
            },
        )
    }
}

#[cfg(any(target_os = "linux", windows, target_os = "macos"))]
impl Applying<super::bundled::Binding, super::bundled::Standby> {
    pub(crate) fn run_file(&self) -> zephyr_kernel_install::recovery::BundledRunFile {
        self.candidate.checked.run_file().clone()
    }

    pub(crate) fn launch_bundled(
        self,
        store: &mut Store,
        supervisor: &Supervisor,
        host: &mut impl SessionHost<super::bundled::Binding, super::bundled::Restored>,
        protect: impl FnOnce(&super::bundled::Binding) -> io::Result<()>,
    ) -> io::Result<(super::bundled::Restored, Journal)> {
        self.launch_pending(
            store,
            host,
            protect,
            |standby, binding, owner, snapshot, journal_store, lifecycle| {
                supervisor.start_bundled(
                    super::bundled::StartInput {
                        standby,
                        binding: &binding,
                        owner,
                        snapshot,
                        store: journal_store,
                    },
                    lifecycle,
                )
            },
        )
    }
}

pub struct Rollback<'a, 'j> {
    pub store: &'a mut Store,
    pub expected: &'j Journal,
    pub owner: ProcessOwner,
    pub supervisor: &'a Supervisor,
}

/// The writer remains exclusively borrowed from the durable claim until
/// completion. No synchronous configuration lock is needed for the launch.
#[must_use]
pub(crate) struct ClaimedRollback<'a> {
    store: &'a mut Store,
    supervisor: &'a Supervisor,
    owner: ProcessOwner,
    transition: Transition,
    claimed: Journal,
    crash_loop: bool,
}

impl<'a> Rollback<'a, '_> {
    /// Keep the old operation for retiring its live process. Completion and
    /// any interrupted recovery belong exclusively to the new user intent.
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    pub(crate) fn undo(
        self,
        current: Snapshot,
        stopping: &dyn Fn() -> bool,
    ) -> Result<ClaimedRollback<'a>, Failure> {
        let transition = *self.expected.active().ok_or(Failure::Stale)?;
        let run = self
            .owner
            .run
            .durable()
            .map_err(|_session| Failure::Stale)?;
        if self.owner.role != ProcessRole::Primary
            || self.owner.run != RunRef::new(run.instance, 0)
            || transition.current() != Some(current)
        {
            return Err(Failure::Stale);
        }
        if stopping() || self.store.stop_requested().map_err(|_io| Failure::Frozen)? {
            return Err(Failure::Stopped);
        }
        let next = self
            .expected
            .undo(transition.change, self.owner.operation, run)
            .map_err(|_state| Failure::Stale)?;
        let claimed = self
            .store
            .update(self.expected, |_| Ok(next))
            .map_err(|_io| Failure::Frozen)?;
        Ok(ClaimedRollback {
            store: self.store,
            supervisor: self.supervisor,
            owner: self.owner,
            transition,
            claimed,
            crash_loop: false,
        })
    }

    /// Call from the blocking pool under outer lifecycle ownership. The host
    /// must revalidate intent and protection before requesting crash recovery.
    pub fn native(
        self,
        root: &Path,
        key: &[u8; 32],
        host: &mut impl SessionHost,
        crash_loop: bool,
    ) -> Result<NativeRun, Failure> {
        self.claim(host, crash_loop)?.execute(root, key, host)
    }

    /// For a live observation this only checks the exact generation and
    /// writes the transition. Cold resume also proves prior retirement.
    pub(crate) fn claim<B, R>(
        self,
        host: &mut impl SessionHost<B, R>,
        crash_loop: bool,
    ) -> Result<ClaimedRollback<'a>, Failure> {
        let expected = self.expected;
        let owner = self.owner;
        let store = &mut *self.store;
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
        if host.stopping() || store.stop_requested().map_err(|_io| Failure::Frozen)? {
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
        Ok(ClaimedRollback {
            store: self.store,
            supervisor: self.supervisor,
            owner,
            transition: *transition,
            claimed,
            crash_loop,
        })
    }
}

impl ClaimedRollback<'_> {
    pub(super) const fn fallback(&self) -> Option<Snapshot> {
        self.transition.fallback
    }

    pub(crate) fn execute(
        self,
        root: &Path,
        key: &[u8; 32],
        host: &mut impl SessionHost,
    ) -> Result<NativeRun, Failure> {
        self.execute_with(host, |store, supervisor, owner, snapshot, lifecycle| {
            let image = NativeImage::open(store, key, snapshot.id)?;
            let live = supervisor.restore_native(image, root, owner, snapshot, lifecycle)?;
            Ok((live.snapshot, live))
        })
    }

    pub(super) fn execute_with<B, R, H: SessionHost<B, R>>(
        self,
        host: &mut H,
        restore: impl FnOnce(
            &Store,
            &Supervisor,
            ProcessOwner,
            Snapshot,
            &mut H,
        ) -> io::Result<(Snapshot, R)>,
    ) -> Result<R, Failure> {
        let Self {
            store,
            supervisor,
            owner,
            transition,
            claimed,
            crash_loop,
        } = self;
        let change = claimed.active().ok_or(Failure::Frozen)?.change;
        let run = owner.run.durable().map_err(|_session| Failure::Frozen)?;
        let retired =
            matches!(transition.stage, Stage::Restoring(_)) || host.retire(&transition).is_ok();
        let Some(previous) = transition.fallback else {
            return Err(if !retired || crash_loop {
                Failure::RecoveryFailed
            } else {
                Failure::StartFailed
            });
        };
        let snapshot = Snapshot { run, ..previous };
        let result = if retired
            && !host.stopping()
            && !store.stop_requested().map_err(|_io| Failure::Frozen)?
            && store.read().map_err(|_io| Failure::Frozen)? == claimed
        {
            restore(store, supervisor, owner, snapshot, host)
        } else {
            Err(io::ErrorKind::Interrupted.into())
        };
        if host.stopping() || store.stop_requested().map_err(|_io| Failure::Frozen)? {
            store
                .update(&claimed, Journal::stop)
                .map_err(|_io| Failure::Frozen)?;
            return Err(Failure::Stopped);
        }
        let verified = result.as_ref().ok().map(|(proof, _)| *proof);
        store
            .update(&claimed, |j| j.finish_restore(change, run, verified))
            .map_err(|_io| Failure::Frozen)?;
        match result {
            Ok((proof, live)) if proof == snapshot => Ok(live),
            _ => Err(Failure::RecoveryFailed),
        }
    }
}

impl Supervisor {
    fn restore_native(
        &self,
        image: NativeImage,
        root: &Path,
        owner: ProcessOwner,
        snapshot: Snapshot,
        host: &mut impl SessionHost,
    ) -> io::Result<NativeRun> {
        let binding: NativeBinding = serde_json::from_slice(image.context())?;
        host.authorize(&binding)?;
        let build = VerifiedBuild::open(root, KernelKind::SingBox)?;
        let (_, checked) = image.recheck(build, &|| !host.stopping())?;
        self.start_native(checked, binding, owner, snapshot, host)
    }

    pub(super) fn start_native(
        &self,
        checked: CheckedConfig,
        binding: NativeBinding,
        owner: ProcessOwner,
        snapshot: Snapshot,
        host: &mut impl SessionHost,
    ) -> io::Result<NativeRun> {
        if checked.native_revision() != Some(binding.source_revision)
            || owner.role != ProcessRole::Primary
            || owner.run != RunRef::new(snapshot.run.instance, 0)
            || owner.run.durable().ok() != Some(snapshot.run)
        {
            return Err(io::ErrorKind::InvalidInput.into());
        }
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
        let live = NativeRun {
            started_at,
            child,
            owner,
            snapshot,
            binding,
            evidence,
        };
        host.commit(&live)?;
        if live.child.try_wait()?.is_some() {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        Ok(live)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires ZEPHYR_RELEASE_DIR with the official host archive"]
    fn official_abandoned_admission_removes_plaintext() -> Result<(), Box<dyn std::error::Error>> {
        use std::fs;
        use zephyr_kernel::extension::pinned_plan;
        use zephyr_kernel_install::{NativeSource, StagedBuild};

        let home = tempfile::tempdir()?;
        let root = home.path();
        let kind = KernelKind::SingBox;
        let plan = pinned_plan(kind)?;
        let name = plan.url.path().rsplit('/').next().ok_or("archive")?;
        let releases = std::env::var_os("ZEPHYR_RELEASE_DIR").ok_or("release dir")?;
        let archive = fs::read(Path::new(&releases).join(name))?;
        drop(StagedBuild::pinned(root, kind, &archive)?.install()?);
        let original = root.join("source.jsonc");
        let rules = root.join("local.json");
        fs::write(&original, br#"{"route":{"rule_set":[{"type":"local","tag":"test","format":"source","path":"local.json"}]}}"#)?;
        fs::write(
            &rules,
            br#"{"version":3,"rules":[{"domain":["fixture.invalid"]}]}"#,
        )?;
        let (source, _) = NativeSource::select(&original)
            .and_then(|doc| doc.attach(&[rules]))
            .map_err(|_issue| "attachment")?;
        let mut store = Store::acquire(root)?;
        let key = [8; 32];
        let check = FallbackCheck {
            root,
            key: &key,
            source: None,
            authorize: &|_| Ok(()),
        };
        for action in 0..3 {
            let checked = source
                .check(VerifiedBuild::open(root, kind)?, &|| true)
                .map_err(|_issue| "check")?;
            let work = checked.working_directory().to_owned();
            let outer = work
                .ancestors()
                .find(|path| {
                    path.file_name()
                        .is_some_and(|n| n.to_string_lossy().starts_with(".candidate-"))
                })
                .ok_or("workspace")?;
            let binding = NativeBinding {
                profile: "cleanup".to_owned(),
                source_revision: checked.native_revision().ok_or("revision")?,
                intent_revision: 1,
            };
            let current = store.read()?;
            let ready = NativeCandidate::prepare(
                &source,
                checked,
                &key,
                ProcessOwner::primary(1),
                binding,
            )?
            .reserve(&mut store, &current, None, None)?
            .preflight(&mut store, &check)?;
            assert!(work.join("local.json").is_file());
            match action {
                0 => ready.cancel(&mut store)?,
                1 => {
                    let change = ready.pending.change;
                    drop(ready);
                    store.update(&store.read()?, |j| j.cancel(change))?;
                }
                _ => {
                    Store::request_stop(root)?;
                    assert!(ready.begin(&mut store, None).is_err());
                    assert!(store.stop_requested()?);
                }
            }
            assert!(!outer.try_exists()?);
            assert_eq!(store.read()?.resume(), Resume::Normal);
        }
        Ok(())
    }

    #[derive(Default)]
    struct Host {
        retired: usize,
        stop_at: Option<usize>,
    }

    impl SessionHost for Host {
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
        fn commit(&mut self, _: &NativeRun) -> io::Result<()> {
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

    struct ProofHost;
    impl SessionHost<(), ()> for ProofHost {
        fn stopping(&self) -> bool {
            false
        }
        fn retire(&mut self, _: &Transition) -> io::Result<()> {
            Ok(())
        }
        fn authorize(&self, _: &()) -> io::Result<()> {
            Ok(())
        }
        fn commit(&mut self, _: &()) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn only_durable_applying_can_arm_before_retirement() -> io::Result<()> {
        for durable in [false, true] {
            let root = tempfile::tempdir()?;
            let mut store = Store::acquire(root.path())?;
            let candidate =
                Candidate::prepare_with(ProcessOwner::primary(1), (), (), |_, _, id| {
                    SealedSnapshot::seal(&[7; 32], id, vec![1])
                })?;
            let current = store.read()?;
            let pending = candidate.reserve(&mut store, &current, None, None)?;
            let expected = pending
                .expected
                .apply(pending.change, None)
                .map_err(io::Error::other)?;
            if durable {
                store.apply_reserved(&pending.expected, pending.change, None)?;
            } else {
                store.cancel_reserved(&pending.expected, pending.change)?;
            }
            let applying = Applying {
                #[cfg(any(windows, target_os = "macos"))]
                host: None,
                standby: None,
                expected,
                candidate: pending,
            };
            let mut armed = false;
            let result = applying.launch_pending(
                &mut store,
                &mut ProofHost,
                |_| {
                    armed = true;
                    Err(io::ErrorKind::PermissionDenied.into())
                },
                |_, _, _, _, _, _| panic!("unprotected launch"),
            );
            assert!(result.is_err());
            assert_eq!(armed, durable);
            assert_eq!(store.read()?.active().is_some(), durable);
        }
        Ok(())
    }

    #[test]
    fn mismatched_restore_proof_fails_the_caller_and_the_journal(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let (supervisor, mut exits) = Supervisor::channel();
        let root = tempfile::tempdir()?;
        let mut store = Store::acquire(root.path())?;
        let image = |id: u8| SealedSnapshot::seal(&[9; 32], [id; 16], vec![id]);
        let snapshot = |id: u8| -> io::Result<Snapshot> {
            Ok(Snapshot {
                id: [id; 16],
                run: ProcessOwner::primary(u64::from(id))
                    .run
                    .durable()
                    .map_err(io::Error::other)?,
            })
        };
        let old = snapshot(1)?;
        let change = Change {
            operation: 3,
            target: snapshot(2)?,
        };
        let pending = store.reserve(&store.read()?, change, Some(old), &[image(1)?, image(2)?])?;
        let applying = store.update(&pending, |j| j.apply(change, Some(old)))?;
        let mut host = ProofHost;
        let claim = Rollback {
            store: &mut store,
            expected: &applying,
            owner: ProcessOwner::primary(3),
            supervisor: &supervisor,
        }
        .claim(&mut host, false)
        .map_err(|_failed| "claim")?;
        // Simulate successful host checks for the right bytes on a retired run.
        let result = claim.execute_with(&mut host, |_, _, _, expected, _| {
            assert_eq!(expected.id, old.id);
            assert_ne!(expected.run, old.run);
            Ok((old, ()))
        });
        assert_eq!(result.err(), Some(Failure::RecoveryFailed));
        assert_eq!(store.read()?.resume(), Resume::Repair);
        assert!(exits.try_recv().is_err());
        Ok(())
    }
}
