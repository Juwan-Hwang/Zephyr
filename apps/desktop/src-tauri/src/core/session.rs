//! One foreground slot for supervised extensions. The checked delivery and
//! controller are available only through a generation-bound managed session.
use super::{CoreData, ManagedChild};
use crate::kernel::supervisor::{
    native::NativeObservation,
    recovery::{NativeBinding, NativeRun, SessionHost},
    ProcessOwner,
};
#[cfg(any(target_os = "linux", windows, target_os = "macos"))]
use crate::kernel::{
    providers::{recovery::Binding, Effective},
    supervisor::recovery::managed::{ManagedRun, Protocol},
};
use std::sync::Arc;
use zephyr_kernel::{
    recovery::{Journal, Snapshot, Stage},
    KernelKind,
};

/// Keep the host's revocable policy with the foreground generation. The
/// callbacks must read current host state, never capture a positive decision.
#[cfg(any(target_os = "linux", windows, target_os = "macos"))]
#[derive(Clone)]
pub struct ManagedAccess {
    pub authorize: std::sync::Arc<Authorize>,
    pub resolve: std::sync::Arc<Resolve>,
}

#[cfg(any(target_os = "linux", windows, target_os = "macos"))]
type Authorize = dyn Fn(&Binding) -> std::io::Result<()> + Send + Sync;
#[cfg(any(target_os = "linux", windows, target_os = "macos"))]
type Resolve =
    dyn Fn(&Binding) -> std::io::Result<zephyr_kernel_install::VerifiedBuild> + Send + Sync;

pub struct ExtensionSession {
    pub owner: ProcessOwner,
    pub snapshot: Snapshot,
    pub mode: Mode,
    fallback: Option<RecoveryFallback>,
}

pub enum Mode {
    Native {
        binding: NativeBinding,
        evidence: NativeObservation,
    },
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    Managed {
        binding: Binding,
        access: ManagedAccess,
        receipt: std::sync::Arc<zephyr_kernel_install::BuildReceipt>,
        audited: std::sync::Arc<zephyr_kernel::managed::AuditedConfig>,
        effective: std::sync::Arc<Effective>,
    },
    #[cfg(target_os = "linux")]
    Routed {
        binding: Binding,
        access: ManagedAccess,
        receipt: Arc<zephyr_kernel_install::BuildReceipt>,
        document: Arc<zephyr_kernel::xray::render::Audited>,
    },
}

#[cfg(any(target_os = "linux", windows, target_os = "macos"))]
impl Mode {
    pub(crate) const fn refresh_access(&self) -> Option<(&Binding, &ManagedAccess)> {
        match self {
            Self::Native { .. } => None,
            Self::Managed {
                binding, access, ..
            } => Some((binding, access)),
            #[cfg(target_os = "linux")]
            Self::Routed {
                binding, access, ..
            } => Some((binding, access)),
        }
    }

    pub(crate) const fn binding(&self) -> Option<&Binding> {
        match self.refresh_access() {
            Some((binding, _)) => Some(binding),
            None => None,
        }
    }
}

/// Copy the policy and checked identity, without retaining the process, a
/// build lease or the delivery bytes across a delay.
#[derive(Clone)]
pub(crate) enum RecoveryAccess {
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    Bundled(Arc<crate::kernel::supervisor::bundled::Access>),
    Native(NativeBinding),
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    Managed {
        binding: Box<Binding>,
        receipt: std::sync::Arc<zephyr_kernel_install::BuildReceipt>,
        access: ManagedAccess,
    },
}

impl RecoveryAccess {
    pub(crate) fn elevated(&self) -> bool {
        match self {
            #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
            Self::Managed { binding, .. } => binding.elevated,
            #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
            Self::Bundled(access) => access.elevated,
            Self::Native(_) => false,
        }
    }
}

/// One non-recursive reference to the last stable run. No process,
/// secret, live configuration or earlier fallback travels with it.
pub(crate) struct RecoverySource {
    pub snapshot: Snapshot,
    pub access: RecoveryAccess,
}

/// A cold restart retains only a reference. The previous application's
/// grants cannot be reused, and ordinary retries must not probe a second build.
#[derive(Clone)]
pub(crate) enum RecoveryFallback {
    Live(Arc<RecoverySource>),
    Archived(Snapshot),
}

pub(crate) struct RecoverySources {
    pub current: Arc<RecoverySource>,
    pub fallback: Option<RecoveryFallback>,
}

impl RecoverySources {
    pub fn get(&self, expected: Snapshot) -> std::io::Result<Arc<RecoverySource>> {
        if self.current.snapshot == expected {
            return Ok(Arc::clone(&self.current));
        }
        match &self.fallback {
            Some(RecoveryFallback::Live(old)) if old.snapshot == expected => Ok(Arc::clone(old)),
            _ => Err(changed()),
        }
    }
}

impl ExtensionSession {
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    pub(crate) const fn has_live_fallback(&self) -> bool {
        matches!(self.fallback, Some(RecoveryFallback::Live(_)))
    }

    pub(crate) fn sources(&self) -> RecoverySources {
        RecoverySources {
            current: Arc::new(RecoverySource {
                snapshot: self.snapshot,
                access: self.recovery_access(),
            }),
            fallback: self.fallback.clone(),
        }
    }

    pub(crate) fn recovery_access(&self) -> RecoveryAccess {
        #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
        let managed =
            |binding: &Binding, receipt: &Arc<_>, access: &ManagedAccess| RecoveryAccess::Managed {
                binding: Box::new(binding.clone()),
                receipt: Arc::clone(receipt),
                access: access.clone(),
            };
        match &self.mode {
            Mode::Native { binding, .. } => RecoveryAccess::Native(binding.clone()),
            #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
            Mode::Managed {
                binding,
                receipt,
                access,
                ..
            } => managed(binding, receipt, access),
            #[cfg(target_os = "linux")]
            Mode::Routed {
                binding,
                receipt,
                access,
                ..
            } => managed(binding, receipt, access),
        }
    }
}

pub(crate) trait ForegroundRun: Sized {
    type Binding: Clone + Eq;
    type Access;
    fn accepts(mode: &Mode) -> bool;
    fn identity(&self) -> (ProcessOwner, Snapshot, &Self::Binding);
    fn current(&self) -> bool;
    fn into_state(self, access: Self::Access) -> CoreData;
}

impl ForegroundRun for NativeRun {
    type Binding = NativeBinding;
    type Access = ();
    fn accepts(mode: &Mode) -> bool {
        matches!(mode, Mode::Native { .. })
    }
    fn identity(&self) -> (ProcessOwner, Snapshot, &NativeBinding) {
        (self.owner, self.snapshot, &self.binding)
    }
    fn current(&self) -> bool {
        self.child.native_current(self.owner)
    }
    fn into_state(self, (): ()) -> CoreData {
        CoreData {
            process: Some(self.child),
            kernel: KernelKind::SingBox,
            instance_revision: self.owner.run.instance,
            started_at: Some(self.started_at),
            extension: Some(ExtensionSession {
                owner: self.owner,
                snapshot: self.snapshot,
                fallback: None,
                mode: Mode::Native {
                    binding: self.binding,
                    evidence: self.evidence,
                },
            }),
            ..CoreData::new()
        }
    }
}

#[cfg(any(target_os = "linux", windows, target_os = "macos"))]
impl ForegroundRun for ManagedRun {
    type Binding = Binding;
    type Access = ManagedAccess;
    fn accepts(mode: &Mode) -> bool {
        mode.binding().is_some()
    }
    fn identity(&self) -> (ProcessOwner, Snapshot, &Binding) {
        (self.owner, self.snapshot, &self.binding)
    }
    fn current(&self) -> bool {
        self.current()
    }
    fn into_state(self, access: ManagedAccess) -> CoreData {
        // Keep the per-process transport out of legacy port-only requests.
        let kernel = self.binding.build.kind;
        let mode = match self.protocol {
            Protocol::Clash { audited, effective } => Mode::Managed {
                binding: self.binding,
                receipt: self.receipt,
                access,
                audited,
                effective,
            },
            #[cfg(target_os = "linux")]
            Protocol::Routed(document) => Mode::Routed {
                binding: self.binding,
                receipt: self.receipt,
                access,
                document,
            },
        };
        CoreData {
            process: Some(self.child),
            kernel,
            instance_revision: self.owner.run.instance,
            started_at: Some(self.started_at),
            runtime_facts: self.facts,
            extension: Some(ExtensionSession {
                owner: self.owner,
                snapshot: self.snapshot,
                fallback: None,
                mode,
            }),
            ..CoreData::new()
        }
    }
}

#[cfg(any(target_os = "linux", windows, target_os = "macos"))]
impl ForegroundRun for crate::kernel::supervisor::bundled::Restored {
    type Binding = crate::kernel::supervisor::bundled::Binding;
    type Access = ();

    fn accepts(_: &Mode) -> bool {
        // Displacing an extension requires an explicit journal snapshot.
        false
    }

    fn identity(&self) -> (ProcessOwner, Snapshot, &Self::Binding) {
        (self.owner, self.snapshot, &self.binding)
    }

    fn current(&self) -> bool {
        self.current()
    }

    fn into_state(self, (): ()) -> CoreData {
        #[cfg(any(windows, target_os = "macos"))]
        {
            super::tun_manager::clear_live_tun_override();
            super::tun_manager::set_tun_mode(self.binding.elevated);
        }
        CoreData {
            instance_revision: self.owner.run.instance,
            process: Some(self.child),
            started_at: Some(self.started_at),
            last_port: Some(self.binding.port),
            last_secret: self.binding.secret,
            speed_test_group_owned: self.binding.speed.is_some().then_some(true),
            speed_test_listener: None,
            last_custom_args: Some(Vec::new()),
            last_config_path: self.applied.text.profile.as_ref().map(|p| p.name.clone()),
            runtime_facts: self.facts,
            applied: Some(self.applied),
            ..CoreData::new()
        }
    }
}

impl CoreData {
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    pub(crate) fn replace_refresh_access(
        &mut self,
        owner: ProcessOwner,
        expected: &ManagedAccess,
        replacement: ManagedAccess,
    ) -> bool {
        let Some(session) = self.extension.as_mut().filter(|s| s.owner == owner) else {
            return false;
        };
        let access = match &mut session.mode {
            Mode::Native { .. } => return false,
            Mode::Managed { access, .. } => access,
            #[cfg(target_os = "linux")]
            Mode::Routed { access, .. } => access,
        };
        if !Arc::ptr_eq(&access.authorize, &expected.authorize) {
            return false;
        }
        *access = replacement;
        true
    }

    #[must_use]
    pub const fn extension_session(&self) -> Option<&ExtensionSession> {
        self.extension.as_ref()
    }

    #[must_use]
    pub fn native_session(&self) -> Option<&ExtensionSession> {
        self.extension
            .as_ref()
            .filter(|s| NativeRun::accepts(&s.mode))
    }

    /// A stale result returns its own handle for retirement outside the lock.
    /// Recovery can skip a failed instance, but may never reuse its revision.
    pub(crate) fn publish_extension<R: ForegroundRun>(
        &mut self,
        expected: u64,
        live: R,
        access: R::Access,
    ) -> Result<(), Box<R>> {
        let (owner, snapshot, _) = live.identity();
        if self.instance_revision != expected
            || self.started_at.is_some()
            || self.process.is_some()
            || self.run_ref().is_some()
            || self.runtime_reload_unconfirmed
            || owner.run.instance <= expected
            || owner.run.durable().ok() != Some(snapshot.run)
            || !live.current()
        {
            return Err(Box::new(live));
        }
        *self = live.into_state(access);
        Ok(())
    }

    /// Delayed exits and timers cannot take the handle from a newer owner.
    /// The caller persists the stop or restore intent before taking the child.
    #[must_use]
    pub(crate) fn retire_extension(&mut self, owner: ProcessOwner) -> Option<ManagedChild> {
        if self.extension.as_ref()?.owner != owner {
            return None;
        }
        let child = self.process.take()?;
        *self = Self {
            instance_revision: self.instance_revision.saturating_add(1),
            ..Self::new()
        };
        Some(child)
    }
}

/// Captured under the state lock. No lock is held across file I/O or wait.
pub struct ExtensionStop {
    owner: ProcessOwner,
    snapshot: Snapshot,
}

impl ExtensionSession {
    #[must_use]
    pub const fn stop_request(&self) -> ExtensionStop {
        ExtensionStop {
            owner: self.owner,
            snapshot: self.snapshot,
        }
    }
}

impl ExtensionStop {
    /// The user has already persisted a stop while a transition owns the
    /// writer. Take only the captured handle, never a later replacement.
    pub(crate) fn interrupt(self, state: &std::sync::Mutex<CoreData>) -> std::io::Result<()> {
        let mut slot = state.lock().map_err(|_poison| changed())?;
        if slot
            .extension_session()
            .is_none_or(|s| s.snapshot != self.snapshot)
        {
            return Err(changed());
        }
        let child = slot.retire_extension(self.owner).ok_or_else(changed)?;
        drop(slot);
        child.terminate()
    }

    /// Hold the installation writer until the child has actually exited. A
    /// stale UI request may neither stop nor mark a replacement as stopped.
    pub fn execute(
        self,
        store: &mut zephyr_kernel_install::recovery::Store,
        state: &std::sync::Mutex<CoreData>,
    ) -> std::io::Result<()> {
        use std::io;
        use zephyr_kernel::recovery::Resume;
        let stale = || io::Error::other("extension session changed");
        let journal = store.read()?;
        let active = journal.active().ok_or_else(stale)?;
        if active.change.operation != self.owner.operation
            || active.current() != Some(self.snapshot)
        {
            return Err(stale());
        }
        let lock = || state.lock().map_err(|_poison| stale());
        if !lock()?
            .extension_session()
            .is_some_and(|session| session.owner == self.owner && session.snapshot == self.snapshot)
        {
            return Err(stale());
        }
        if journal.resume() != Resume::Stopped {
            store.update(&journal, Journal::stop)?;
        }
        self.interrupt(state)
    }
}

/// Ownership of the foreground slot while the lifecycle guards are held.
/// Only capture a stopped slot after reconciling any durable prior run.
/// The two callbacks re-read stop intent and the fields this action owns.
pub(crate) type NativeOwner<'a> = SessionOwner<'a, NativeRun>;

impl NativeOwner<'_> {
    pub fn publish(&mut self, live: NativeRun) -> std::io::Result<()> {
        self.publish_with(live, ())
    }
}

pub(crate) struct SessionOwner<'a, R: ForegroundRun> {
    slot: &'a std::sync::Mutex<CoreData>,
    revision: u64,
    active: Option<(ProcessOwner, Snapshot)>,
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    bundled: Option<(
        &'a crate::kernel::supervisor::bundled::Verified,
        Snapshot,
        Option<u64>,
    )>,
    stopping: &'a dyn Fn() -> bool,
    allowed: &'a dyn Fn(&R::Binding) -> std::io::Result<()>,
    committed: Option<(ProcessOwner, Snapshot, R::Binding)>,
    uncertain: bool,
}

impl<'a, R: ForegroundRun> SessionOwner<'a, R> {
    /// The stop callback only samples the atomic stop epoch. It must be safe
    /// to call under the foreground slot lock and cannot perform file I/O.
    #[cfg(test)]
    pub fn capture(
        slot: &'a std::sync::Mutex<CoreData>,
        revision: u64,
        stopping: &'a dyn Fn() -> bool,
        allowed: &'a dyn Fn(&R::Binding) -> std::io::Result<()>,
    ) -> std::io::Result<Self> {
        Self::capture_for(slot, revision, stopping, allowed, None)
    }

    /// Only an exact journal displacement can authorize a cross-format
    /// retirement. Ordinary capture remains restricted to the same mode.
    pub fn capture_for(
        slot: &'a std::sync::Mutex<CoreData>,
        revision: u64,
        stopping: &'a dyn Fn() -> bool,
        allowed: &'a dyn Fn(&R::Binding) -> std::io::Result<()>,
        replacing: Option<Snapshot>,
    ) -> std::io::Result<Self> {
        let state = slot.lock().map_err(|_poison| changed())?;
        let active = state
            .extension_session()
            .filter(|s| {
                replacing.map_or_else(|| R::accepts(&s.mode), |expected| s.snapshot == expected)
            })
            .map(|s| (s.owner, s.snapshot));
        if state.instance_revision() != revision
            || replacing.is_some_and(|old| active.is_none_or(|(_, live)| live != old))
            || state.runtime_reload_unconfirmed()
            || state.process().is_some() != active.is_some()
            || state.started_at().is_some() != active.is_some()
            || state.run_ref() != active.map(|(owner, _)| owner.run)
        {
            return Err(changed());
        }
        drop(state);
        Ok(Self {
            slot,
            revision,
            active,
            #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
            bundled: None,
            stopping,
            allowed,
            committed: None,
            uncertain: false,
        })
    }

    /// Ordinary primaries have no extension session. Only the verified
    /// foreground process and the journal's exact displaced image may retire.
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    pub fn capture_bundled(
        slot: &'a std::sync::Mutex<CoreData>,
        previous: &'a crate::kernel::supervisor::bundled::Verified,
        snapshot: Snapshot,
        stopping: &'a dyn Fn() -> bool,
        allowed: &'a dyn Fn(&R::Binding) -> std::io::Result<()>,
    ) -> std::io::Result<Self> {
        Self::capture_ordinary(slot, previous, snapshot, None, stopping, allowed)
    }

    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    pub(crate) fn capture_ordinary(
        slot: &'a std::sync::Mutex<CoreData>,
        previous: &'a crate::kernel::supervisor::bundled::Verified,
        snapshot: Snapshot,
        observing: Option<u64>,
        stopping: &'a dyn Fn() -> bool,
        allowed: &'a dyn Fn(&R::Binding) -> std::io::Result<()>,
    ) -> std::io::Result<Self> {
        let state = slot.lock().map_err(|_poison| changed())?;
        if stopping()
            || !previous.owns_slot(&state)
            || (observing.is_none() && !previous.current(&state))
            || state.run_ref().and_then(|run| run.durable().ok()) != Some(snapshot.run)
        {
            return Err(changed());
        }
        let revision = state.instance_revision();
        drop(state);
        Ok(Self {
            slot,
            revision,
            active: None,
            bundled: Some((previous, snapshot, observing)),
            stopping,
            allowed,
            committed: None,
            uncertain: false,
        })
    }

    #[must_use]
    pub fn snapshot(&self) -> Option<Snapshot> {
        #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
        if let Some((_, snapshot, _)) = self.bundled {
            return Some(snapshot);
        }
        self.active.map(|(_, snapshot)| snapshot)
    }

    /// After an unsuccessful launch, move slot ownership (including any
    /// retirement uncertainty) to the protocol of the verified fallback.
    pub(crate) fn transfer<'b, T: ForegroundRun>(
        self,
        allowed: &'b dyn Fn(&T::Binding) -> std::io::Result<()>,
    ) -> SessionOwner<'b, T>
    where
        'a: 'b,
    {
        SessionOwner {
            slot: self.slot,
            revision: self.revision,
            active: self.active,
            #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
            bundled: self.bundled,
            stopping: self.stopping,
            allowed,
            committed: None,
            uncertain: self.uncertain,
        }
    }

    /// Keep A when an unproven B is displaced by C. A restored run
    /// starts a fresh chain and must not inherit the failed target.
    pub fn stable(&self, journal: &Journal) -> std::io::Result<Option<Arc<RecoverySource>>> {
        let Some((owner, snapshot)) = self.active else {
            return Ok(None);
        };
        let transition = journal.active().ok_or_else(changed)?;
        if transition.current() != Some(snapshot) || transition.change.operation != owner.operation
        {
            return Err(changed());
        }
        let slot = self.slot.lock().map_err(|_poison| changed())?;
        let session = slot
            .extension_session()
            .filter(|s| s.owner == owner && s.snapshot == snapshot)
            .ok_or_else(changed)?;
        let sources = session.sources();
        drop(slot);
        if transition.stage == Stage::Observing {
            transition.fallback.map(|old| sources.get(old)).transpose()
        } else {
            Ok(Some(sources.current))
        }
    }

    /// Publish only the exact authorized result, after its durable transition.
    /// Drop a rejected handle outside the state mutex.
    pub fn publish_with(&mut self, live: R, access: R::Access) -> std::io::Result<()> {
        self.publish_replacing(live, access, None)
    }

    pub fn publish_replacing(
        &mut self,
        live: R,
        access: R::Access,
        fallback: Option<Arc<RecoverySource>>,
    ) -> std::io::Result<()> {
        self.publish_retry(live, access, fallback.map(RecoveryFallback::Live))
    }

    pub fn publish_retry(
        &mut self,
        live: R,
        access: R::Access,
        fallback: Option<RecoveryFallback>,
    ) -> std::io::Result<()> {
        let (live_owner, live_snapshot, live_binding) = live.identity();
        if self.uncertain
            || (self.stopping)()
            || self
                .committed
                .as_ref()
                .is_none_or(|(owner, snapshot, binding)| {
                    *owner != live_owner || *snapshot != live_snapshot || binding != live_binding
                })
        {
            return Err(changed());
        }
        (self.allowed)(live_binding)?;
        let mut state = self.slot.lock().map_err(|_poison| changed())?;
        // A stop can finish while authorization is reading system state. If
        // it starts after this sample, its slot lookup will see the new run.
        if (self.stopping)() {
            drop(state);
            return Err(changed());
        }
        let published = state.publish_extension(self.revision, live, access);
        if let (Ok(()), Some(extension)) = (&published, &mut state.extension) {
            extension.fallback = fallback;
        }
        drop(state);
        published.map_err(|_retire| changed())?;
        self.committed = None;
        Ok(())
    }
}

fn changed() -> std::io::Error {
    std::io::ErrorKind::Interrupted.into()
}

impl<R: ForegroundRun> SessionHost<R::Binding, R> for SessionOwner<'_, R> {
    fn stopping(&self) -> bool {
        (self.stopping)()
    }

    fn retire(&mut self, transition: &zephyr_kernel::recovery::Transition) -> std::io::Result<()> {
        if self.uncertain {
            return Err(changed());
        }
        let mut state = self.slot.lock().map_err(|_poison| changed())?;
        if state.instance_revision() != self.revision {
            return Err(changed());
        }
        self.committed = None;
        #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
        if let Some((previous, snapshot, observing)) = self.bundled {
            let owned = match observing {
                Some(operation) => {
                    transition.stage == Stage::Observing
                        && transition.change.operation == operation
                        && transition.change.target == snapshot
                        && previous.owns_slot(&state)
                }
                None => {
                    transition.stage == Stage::Applying
                        && transition.displaced == Some(snapshot)
                        && transition.fallback == Some(snapshot)
                        && previous.current(&state)
                }
            };
            if !owned {
                return Err(changed());
            }
            let revision = self.revision.checked_add(1).ok_or_else(changed)?;
            #[cfg(any(windows, target_os = "macos"))]
            {
                let stop = super::core_process::BundledStop::capture(&state).ok_or_else(changed)?;
                drop(state);
                self.uncertain = true;
                let stopped = stop.execute()?;
                state = self.slot.lock().map_err(|_poison| changed())?;
                stopped.finish(&mut state).map_err(|_| changed())?;
            }
            #[cfg(not(any(windows, target_os = "macos")))]
            let child = state.take_process().ok_or_else(changed)?;
            let retired = std::mem::replace(
                &mut *state,
                CoreData {
                    instance_revision: revision,
                    ..CoreData::new()
                },
            );
            drop(state);
            drop(retired);
            self.revision = revision;
            #[cfg(not(any(windows, target_os = "macos")))]
            {
                self.uncertain = true;
                child.terminate()?;
            }
            self.uncertain = false;
            self.bundled = None;
            return Ok(());
        }
        let Some((owner, snapshot)) = self.active else {
            if state.process().is_some()
                || state.started_at().is_some()
                || state.run_ref().is_some()
            {
                return Err(changed());
            }
            return Ok(());
        };
        let displaced = transition.stage == zephyr_kernel::recovery::Stage::Applying
            && Some(snapshot) == transition.displaced;
        let current = owner.operation == transition.change.operation
            && Some(snapshot) == transition.current();
        if !(displaced || current)
            || state
                .extension_session()
                .is_none_or(|s| s.snapshot != snapshot)
        {
            return Err(changed());
        }
        let child = state.retire_extension(owner).ok_or_else(changed)?;
        self.revision = state.instance_revision();
        drop(state);
        self.uncertain = true;
        child.terminate()?;
        self.uncertain = false;
        self.active = None;
        Ok(())
    }

    fn authorize(&self, binding: &R::Binding) -> std::io::Result<()> {
        if self.uncertain || self.stopping() {
            return Err(changed());
        }
        (self.allowed)(binding)
    }

    fn commit(&mut self, live: &R) -> std::io::Result<()> {
        let (owner, snapshot, binding) = live.identity();
        self.authorize(binding)?;
        let state = self.slot.lock().map_err(|_poison| changed())?;
        if self.snapshot().is_some()
            || self.committed.is_some()
            || state.instance_revision() != self.revision
            || state.process().is_some()
            || state.started_at().is_some()
            || state.run_ref().is_some()
        {
            return Err(changed());
        }
        drop(state);
        self.committed = Some((owner, snapshot, binding.clone()));
        Ok(())
    }
}
