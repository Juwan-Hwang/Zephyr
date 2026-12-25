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
