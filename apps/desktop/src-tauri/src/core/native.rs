//! A native session has no canonical YAML or managed control plane. Publish
//! the evidence and process together under the same `CoreState` guard.
use super::{CoreData, ManagedChild};
use crate::kernel::supervisor::{
    native::NativeObservation,
    recovery::{NativeBinding, NativeRun},
    ProcessOwner,
};
use zephyr_kernel::{recovery::Snapshot, KernelKind};

pub struct NativeSession {
    pub owner: ProcessOwner,
    pub snapshot: Snapshot,
    pub binding: NativeBinding,
    pub evidence: NativeObservation,
}

impl CoreData {
    #[must_use]
    pub const fn native_session(&self) -> Option<&NativeSession> {
        self.native.as_ref()
    }

    /// A stale result returns its own handle for retirement outside the lock.
    /// Recovery can skip the failed instance, but may never reuse its revision.
    pub fn publish_native(&mut self, expected: u64, live: NativeRun) -> Result<(), Box<NativeRun>> {
        let run = live.owner.run;
        if self.instance_revision != expected
            || self.started_at.is_some()
            || self.process.is_some()
            || self.runtime_reload_unconfirmed
            || run.instance <= expected
            || run.durable().ok() != Some(live.snapshot.run)
            || !live.child.native_current(live.owner)
        {
            return Err(Box::new(live));
        }
        *self = Self {
            process: Some(live.child),
            kernel: KernelKind::SingBox,
            instance_revision: run.instance,
            started_at: Some(live.started_at),
            native: Some(NativeSession {
                owner: live.owner,
                snapshot: live.snapshot,
                binding: live.binding,
                evidence: live.evidence,
            }),
            ..Self::new()
        };
        Ok(())
    }

    /// Delayed exits and timers cannot take the handle from a newer owner.
    /// The caller persists the stop or restore intent before taking the child.
    #[must_use]
    pub fn retire_native(&mut self, owner: ProcessOwner) -> Option<ManagedChild> {
        if self.native.as_ref()?.owner != owner {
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
pub struct NativeStop {
    owner: ProcessOwner,
    snapshot: Snapshot,
}

impl NativeSession {
    #[must_use]
    pub const fn stop_request(&self) -> NativeStop {
        NativeStop {
            owner: self.owner,
            snapshot: self.snapshot,
        }
    }
}

impl NativeStop {
    /// The user has already persisted a stop while a transition owns the
    /// writer. Take only the captured handle, never a later replacement.
    pub(crate) fn interrupt(self, state: &std::sync::Mutex<CoreData>) -> std::io::Result<()> {
        let mut slot = state.lock().map_err(|_poison| changed())?;
        if slot
            .native_session()
            .is_none_or(|s| s.snapshot != self.snapshot)
        {
            return Err(changed());
        }
        let child = slot.retire_native(self.owner).ok_or_else(changed)?;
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
        use zephyr_kernel::recovery::{Journal, Resume};
        let stale = || io::Error::other("native session changed");
        let journal = store.read()?;
        let active = journal.active().ok_or_else(stale)?;
        if active.change.operation != self.owner.operation
            || active.current() != Some(self.snapshot)
        {
            return Err(stale());
        }
        let lock = || state.lock().map_err(|_poison| stale());
        if !lock()?
            .native_session()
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
pub struct NativeOwner<'a> {
    slot: &'a std::sync::Mutex<CoreData>,
    revision: u64,
    active: Option<(ProcessOwner, Snapshot)>,
    stopping: &'a dyn Fn() -> bool,
    allowed: &'a dyn Fn(&NativeBinding) -> std::io::Result<()>,
    committed: Option<(ProcessOwner, Snapshot, NativeBinding)>,
    uncertain: bool,
}

impl<'a> NativeOwner<'a> {
    /// The stop callback only samples the atomic stop epoch. It must be safe
    /// to call under the foreground slot lock and cannot perform file I/O.
    pub fn capture(
        slot: &'a std::sync::Mutex<CoreData>,
        revision: u64,
        stopping: &'a dyn Fn() -> bool,
        allowed: &'a dyn Fn(&NativeBinding) -> std::io::Result<()>,
    ) -> std::io::Result<Self> {
        let state = slot.lock().map_err(|_poison| changed())?;
        let active = state.native_session().map(|s| (s.owner, s.snapshot));
        if state.instance_revision() != revision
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
            stopping,
            allowed,
            committed: None,
            uncertain: false,
        })
    }

    #[must_use]
    pub fn snapshot(&self) -> Option<Snapshot> {
        self.active.map(|(_, snapshot)| snapshot)
    }

    /// Publish only the exact authorized result, after its durable transition.
    /// Drop a rejected handle outside the state mutex.
    pub fn publish(&mut self, live: NativeRun) -> std::io::Result<()> {
        if self.uncertain
            || (self.stopping)()
            || self
                .committed
                .as_ref()
                .is_none_or(|(owner, snapshot, binding)| {
                    *owner != live.owner || *snapshot != live.snapshot || *binding != live.binding
                })
        {
            return Err(changed());
        }
        (self.allowed)(&live.binding)?;
        let mut state = self.slot.lock().map_err(|_poison| changed())?;
        // A stop can finish while authorization is reading system state. If
        // it starts after this sample, its slot lookup will see the new run.
        if (self.stopping)() {
            drop(state);
            return Err(changed());
        }
        let published = state.publish_native(self.revision, live);
        drop(state);
        published.map_err(|_retire| changed())?;
        self.committed = None;
        Ok(())
    }
}

fn changed() -> std::io::Error {
    std::io::ErrorKind::Interrupted.into()
}

impl crate::kernel::supervisor::recovery::SessionHost for NativeOwner<'_> {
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
                .native_session()
                .is_none_or(|s| s.snapshot != snapshot)
        {
            return Err(changed());
        }
        let child = state.retire_native(owner).ok_or_else(changed)?;
        self.revision = state.instance_revision();
        drop(state);
        self.uncertain = true;
        child.terminate()?;
        self.uncertain = false;
        self.active = None;
        Ok(())
    }

    fn authorize(&self, binding: &NativeBinding) -> std::io::Result<()> {
        if self.uncertain || self.stopping() {
            return Err(changed());
        }
        (self.allowed)(binding)
    }

    fn commit(&mut self, live: &NativeRun) -> std::io::Result<()> {
        self.authorize(&live.binding)?;
        let state = self.slot.lock().map_err(|_poison| changed())?;
        if self.active.is_some()
            || self.committed.is_some()
            || state.instance_revision() != self.revision
            || state.process().is_some()
            || state.started_at().is_some()
            || state.run_ref().is_some()
        {
            return Err(changed());
        }
        drop(state);
        self.committed = Some((live.owner, live.snapshot, live.binding.clone()));
        Ok(())
    }
}
