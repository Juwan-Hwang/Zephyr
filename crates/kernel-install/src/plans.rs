//! One backend-owned preview per target. The desktop supplies fresh opaque
//! IDs. A worker additionally needs its own allocation to publish a result.
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use zephyr_kernel::KernelKind;

pub const PLAN_TTL: Duration = Duration::from_secs(5 * 60);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlanError {
    Superseded,
    Expired,
    Busy,
    Unavailable,
}

pub struct Preparation {
    target: KernelKind,
    id: u128,
    owner: Arc<()>,
}

/// Owned by the async preparation, never by a blocking child. Dropping a
/// cancelled future invalidates its children even if the user never sent a
/// cancellation command. An already published plan survives guard cleanup.
pub struct Work<T, D = ()> {
    plans: Arc<Plans<T, D>>,
    operation: Arc<Preparation>,
}

impl<T, D> Work<T, D> {
    /// A probe or file reader may hold this callback after the async caller
    /// disappears. Neither the worker nor the table is kept alive by it.
    pub fn observer(&self) -> impl Fn() -> bool + Send + Sync + 'static
    where
        T: Send + 'static,
        D: Send + 'static,
    {
        let plans = Arc::downgrade(&self.plans);
        let operation = Arc::downgrade(&self.operation);
        move || match (plans.upgrade(), operation.upgrade()) {
            (Some(store), Some(ticket)) => store.active(&ticket),
            _ => false,
        }
    }

    /// Commit a picked file only while the original async caller still
    /// owns the operation. No blocking worker can publish on its own.
    pub fn preview(self, draft: D) -> Result<Instant, PlanError> {
        self.plans
            .finish(&self.operation, Instant::now(), |deadline| {
                Stage::AwaitingApproval(deadline, draft)
            })
    }

    pub fn publish(self, candidate: T) -> Result<Instant, PlanError> {
        self.plans
            .finish(&self.operation, Instant::now(), |deadline| {
                Stage::Ready(deadline, candidate)
            })
    }

    /// A native confirmation can keep its candidate on the preparing worker.
    /// Never expose a second, claimable copy while the dialog is open.
    pub fn claim_inline(self) -> Result<AdmissionTicket<T, D>, PlanError> {
        self.plans
            .finish(&self.operation, Instant::now(), Stage::Claimed)?;
        Ok(AdmissionTicket { guard: self })
    }
}

impl<T, D> Drop for Work<T, D> {
    fn drop(&mut self) {
        if let Ok(mut plans) = self.plans.0.lock() {
            let target = self.operation.target;
            if plans.get(&target).is_some_and(|entry| {
                matches!(entry.stage, Stage::Working | Stage::Claimed(_))
                    && Arc::ptr_eq(&entry.owner, &self.operation.owner)
            }) {
                plans.remove(&target);
            }
        }
    }
}

enum Stage<T, D> {
    Working,
    AwaitingApproval(Instant, D),
    Ready(Instant, T),
    Claimed(Instant),
}

/// A single reader can verify a candidate outside lifecycle locks. The table
/// retains its cancellation ticket and original deadline until handoff.
pub struct Claim<T, D = ()> {
    ticket: AdmissionTicket<T, D>,
    candidate: T,
}

/// Exclusive, read-only access during a user-requested probe. Hold this
/// until the temporary process has exited, not just until it is spawned.
pub struct Inspection<T, D = ()> {
    ticket: AdmissionTicket<T, D>,
    candidate: Option<T>,
}

impl<T, D> Inspection<T, D> {
    pub fn candidate(&self) -> Result<&T, PlanError> {
        self.ticket.check()?;
        self.candidate.as_ref().ok_or(PlanError::Superseded)
    }
}

impl<T, D> Drop for Inspection<T, D> {
    fn drop(&mut self) {
        let guard = &self.ticket.guard;
        let Ok(mut plans) = guard.plans.0.lock() else {
            return;
        };
        let Some(entry) = plans.get_mut(&guard.operation.target) else {
            return;
        };
        let Stage::Claimed(deadline) = entry.stage else {
            return;
        };
        if Arc::ptr_eq(&entry.owner, &guard.operation.owner) && Instant::now() < deadline {
            if let Some(candidate) = self.candidate.take() {
                // A new claim may start before our Work destructor runs.
                // Give it a fresh owner so the old guard cannot discard it.
                entry.owner = Arc::new(());
                entry.stage = Stage::Ready(deadline, candidate);
            }
        }
    }
}

impl<T, D> Claim<T, D> {
    #[must_use]
    pub const fn candidate(&self) -> &T {
        &self.candidate
    }

    /// Move the payload into an expensive preparation step without consuming
    /// the admission right or extending the time available for review.
    #[must_use]
    pub fn split(self) -> (T, AdmissionTicket<T, D>) {
        (self.candidate, self.ticket)
    }

    pub fn check(&self) -> Result<(), PlanError> {
        self.ticket.check()
    }

    pub fn admit(self) -> Result<T, PlanError> {
        self.ticket.admit()?;
        Ok(self.candidate)
    }
}

/// The original claim stays cancellable while the payload is transformed.
/// This ticket cannot be cloned or obtained by supplying the plan ID again.
pub struct AdmissionTicket<T, D = ()> {
    guard: Work<T, D>,
}

impl<T, D> AdmissionTicket<T, D> {
    /// A long verification must stop on cancellation, replacement or expiry
    /// even when the deferred cleanup task has not yet run.
    pub fn check(&self) -> Result<(), PlanError> {
        self.check_at(Instant::now())
    }

    fn check_at(&self, now: Instant) -> Result<(), PlanError> {
        let operation = &self.guard.operation;
        let plans = self
            .guard
            .plans
            .0
            .lock()
            .map_err(|_e| PlanError::Unavailable)?;
        let entry = plans
            .get(&operation.target)
            .filter(|entry| Arc::ptr_eq(&entry.owner, &operation.owner))
            .ok_or(PlanError::Superseded)?;
        let Stage::Claimed(deadline) = entry.stage else {
            return Err(PlanError::Superseded);
        };
        drop(plans);
        if now >= deadline {
            return Err(PlanError::Expired);
        }
        Ok(())
    }

    /// Call only after admission checks, immediately before the irreversible
    /// part of the handoff. Supersession and cancellation remain atomic here.
    pub fn admit(self) -> Result<(), PlanError> {
        self.admit_at(Instant::now())
    }

    fn admit_at(self, now: Instant) -> Result<(), PlanError> {
        let operation = &self.guard.operation;
        let mut plans = self
            .guard
            .plans
            .0
            .lock()
            .map_err(|_e| PlanError::Unavailable)?;
        let entry = plans
            .get(&operation.target)
            .filter(|entry| Arc::ptr_eq(&entry.owner, &operation.owner))
            .ok_or(PlanError::Superseded)?;
        let Stage::Claimed(deadline) = entry.stage else {
            return Err(PlanError::Superseded);
        };
        plans.remove(&operation.target);
        drop(plans);
        if now >= deadline {
            return Err(PlanError::Expired);
        }
        Ok(())
    }
}

struct Entry<T, D> {
    operation_id: u128,
    id: u128,
    owner: Arc<()>,
    stage: Stage<T, D>,
}

pub struct Plans<T, D = ()>(Mutex<BTreeMap<KernelKind, Entry<T, D>>>);

impl<T, D> Default for Plans<T, D> {
    fn default() -> Self {
        Self(Mutex::default())
    }
}

impl<T, D> Plans<T, D> {
    /// Replace the old intent before starting work. In particular, never hold
    /// the map lock during a filesystem cleanup, a download or a self-check.
    pub fn begin(&self, target: KernelKind, id: u128) -> Result<Preparation, PlanError> {
        self.insert(target, id, id, true)
    }

    /// Reserve picker ownership before submitting blocking file selection.
    pub fn begin_preview(
        self: &Arc<Self>,
        target: KernelKind,
        id: u128,
    ) -> Result<Work<T, D>, PlanError> {
        let operation = Arc::new(self.begin(target, id)?);
        Ok(Work {
            plans: Arc::clone(self),
            operation,
        })
    }

    /// A managed operation has a public cancellation ticket from the start.
    /// Its private plan ID becomes available to the caller only on success.
    pub fn begin_work(
        self: &Arc<Self>,
        target: KernelKind,
        operation_id: u128,
        plan_id: u128,
    ) -> Result<Work<T, D>, PlanError> {
        if operation_id == plan_id {
            return Err(PlanError::Superseded);
        }
        let operation = Arc::new(self.insert(target, operation_id, plan_id, true)?);
        Ok(Work {
            plans: Arc::clone(self),
            operation,
        })
    }

    /// A scheduled refresh must never evict a foreground preview or probe.
    pub fn begin_background(
        self: &Arc<Self>,
        target: KernelKind,
        operation_id: u128,
        plan_id: u128,
    ) -> Result<Work<T, D>, PlanError> {
        if operation_id == plan_id {
            return Err(PlanError::Superseded);
        }
        let operation = Arc::new(self.insert(target, operation_id, plan_id, false)?);
        Ok(Work {
            plans: Arc::clone(self),
            operation,
        })
    }

    fn insert(
        &self,
        target: KernelKind,
        operation_id: u128,
        id: u128,
        replace: bool,
    ) -> Result<Preparation, PlanError> {
        let owner = Arc::new(());
        let entry = Entry {
            operation_id,
            id,
            owner: Arc::clone(&owner),
            stage: Stage::Working,
        };
        let mut entries = self.0.lock().map_err(|_error| PlanError::Unavailable)?;
        if !replace && entries.contains_key(&target) {
            return Err(PlanError::Busy);
        }
        let displaced = entries.insert(target, entry);
        drop(entries);
        drop(displaced);
        Ok(Preparation { target, id, owner })
    }

    #[must_use]
    pub fn active(&self, operation: &Preparation) -> bool {
        self.0.lock().is_ok_and(|plans| {
            plans.get(&operation.target).is_some_and(|entry| {
                matches!(entry.stage, Stage::Working) && Arc::ptr_eq(&entry.owner, &operation.owner)
            })
        })
    }

    /// A draft cannot be taken for delivery. Only its owner can resume it,
    /// and a second approval cannot replace an already running check.
    pub fn preview(&self, operation: Preparation, draft: D) -> Result<Instant, PlanError> {
        self.finish(&operation, Instant::now(), |deadline| {
            Stage::AwaitingApproval(deadline, draft)
        })
    }

    /// Move the draft to a blocking check while the awaiting caller alone
    /// owns publication. Abandoning the caller cancels the approved check.
    pub fn approve_work(
        self: &Arc<Self>,
        target: KernelKind,
        id: u128,
        plan_id: u128,
    ) -> Result<(Work<T, D>, D), PlanError> {
        let (operation, draft) = self.approve(target, id, plan_id)?;
        let work = Work {
            plans: Arc::clone(self),
            operation: Arc::new(operation),
        };
        Ok((work, draft))
    }

    pub fn approve(
        &self,
        target: KernelKind,
        id: u128,
        plan_id: u128,
    ) -> Result<(Preparation, D), PlanError> {
        self.approve_at(target, id, plan_id, Instant::now())
    }

    fn approve_at(
        &self,
        target: KernelKind,
        id: u128,
        plan_id: u128,
        now: Instant,
    ) -> Result<(Preparation, D), PlanError> {
        let mut plans = self.0.lock().map_err(|_error| PlanError::Unavailable)?;
        let entry = plans
            .get_mut(&target)
            .filter(|entry| entry.id == id && plan_id != id)
            .ok_or(PlanError::Superseded)?;
        let Stage::AwaitingApproval(deadline, _) = entry.stage else {
            return Err(PlanError::Busy);
        };
        if now >= deadline {
            let expired = plans.remove(&target);
            drop(plans);
            drop(expired);
            return Err(PlanError::Expired);
        }
        let Stage::AwaitingApproval(_, draft) = std::mem::replace(&mut entry.stage, Stage::Working)
        else {
            return Err(PlanError::Busy);
        };
        entry.id = plan_id;
        let owner = Arc::clone(&entry.owner);
        drop(plans);
        Ok((
            Preparation {
                target,
                id: plan_id,
                owner,
            },
            draft,
        ))
    }

    /// A slow transfer or self-check does not consume the user's review time.
    pub fn publish(&self, operation: Preparation, candidate: T) -> Result<Instant, PlanError> {
        self.publish_at(operation, candidate, Instant::now())
    }

    fn publish_at(
        &self,
        operation: Preparation,
        candidate: T,
        now: Instant,
    ) -> Result<Instant, PlanError> {
        self.finish(&operation, now, |deadline| {
            Stage::Ready(deadline, candidate)
        })
    }

    fn finish(
        &self,
        operation: &Preparation,
        now: Instant,
        make: impl FnOnce(Instant) -> Stage<T, D>,
    ) -> Result<Instant, PlanError> {
        let deadline = now.checked_add(PLAN_TTL).ok_or(PlanError::Expired)?;
        let stage = make(deadline);
        let mut plans = self.0.lock().map_err(|_error| PlanError::Unavailable)?;
        let entry = plans
            .get_mut(&operation.target)
            .filter(|entry| {
                entry.id == operation.id
                    && Arc::ptr_eq(&entry.owner, &operation.owner)
                    && matches!(entry.stage, Stage::Working)
            })
            .ok_or(PlanError::Superseded)?;
        entry.stage = stage;
        drop(plans);
        Ok(deadline)
    }

    /// Remove exactly this operation, even when it is still preparing.
    pub fn cancel(&self, target: KernelKind, id: u128) -> Result<bool, PlanError> {
        self.discard(target, id, None)
    }

    /// Safe to call from a deferred timer after a different plan supersedes it.
    pub fn expire(&self, target: KernelKind, id: u128, now: Instant) -> Result<bool, PlanError> {
        self.discard(target, id, Some(now))
    }

    fn discard(
        &self,
        target: KernelKind,
        id: u128,
        now: Option<Instant>,
    ) -> Result<bool, PlanError> {
        let mut plans = self.0.lock().map_err(|_error| PlanError::Unavailable)?;
        // A caller cancelling a running check knows only the original ID.
        // A timer, in contrast, may only expire the stage that scheduled it.
        if !plans.get(&target).is_some_and(|entry| match now {
            None => entry.id == id || entry.operation_id == id,
            Some(clock) => {
                entry.id == id
                    && match entry.stage {
                        Stage::Working => false,
                        Stage::AwaitingApproval(deadline, _)
                        | Stage::Ready(deadline, _)
                        | Stage::Claimed(deadline) => clock >= deadline,
                    }
            }
        }) {
            return Ok(false);
        }
        let removed = plans.remove(&target);
        drop(plans);
        Ok(removed.is_some())
    }

    /// A probe cannot consume or extend a plan. Cancellation and replacement
    /// remain available while the candidate is out of the table.
    pub fn inspect(
        self: &Arc<Self>,
        target: KernelKind,
        id: u128,
    ) -> Result<Inspection<T, D>, PlanError> {
        let Claim { ticket, candidate } = self.claim(target, id)?;
        Ok(Inspection {
            ticket,
            candidate: Some(candidate),
        })
    }

    /// Claim without holding the table mutex across disk or authorization
    /// checks. Dropping the claim discards only this operation's entry.
    pub fn claim(self: &Arc<Self>, target: KernelKind, id: u128) -> Result<Claim<T, D>, PlanError> {
        let mut plans = self.0.lock().map_err(|_e| PlanError::Unavailable)?;
        let entry = plans
            .get_mut(&target)
            .filter(|entry| entry.id == id)
            .ok_or(PlanError::Superseded)?;
        let Stage::Ready(deadline, _) = entry.stage else {
            return Err(PlanError::Busy);
        };
        if Instant::now() >= deadline {
            let expired = plans.remove(&target);
            drop(plans);
            drop(expired);
            return Err(PlanError::Expired);
        }
        let Stage::Ready(_, candidate) =
            std::mem::replace(&mut entry.stage, Stage::Claimed(deadline))
        else {
            return Err(PlanError::Busy);
        };
        let owner = Arc::clone(&entry.owner);
        drop(plans);
        Ok(Claim {
            ticket: AdmissionTicket {
                guard: Work {
                    plans: Arc::clone(self),
                    operation: Arc::new(Preparation { target, id, owner }),
                },
            },
            candidate,
        })
    }

    /// Consume once. Callers must revalidate the returned snapshot and files
    /// at admission, even when a timer has not fired and the ID is current.
    pub fn take(&self, target: KernelKind, id: u128) -> Result<T, PlanError> {
        self.take_at(target, id, Instant::now())
    }

    fn take_at(&self, target: KernelKind, id: u128, now: Instant) -> Result<T, PlanError> {
        let mut plans = self.0.lock().map_err(|_error| PlanError::Unavailable)?;
        let entry = plans
            .get(&target)
            .filter(|entry| entry.id == id)
            .ok_or(PlanError::Superseded)?;
        if !matches!(entry.stage, Stage::Ready(..)) {
            return Err(PlanError::Busy);
        }
        let entry = plans.remove(&target);
        drop(plans);
        let Some(Stage::Ready(deadline, candidate)) = entry.map(|removed| removed.stage) else {
            return Err(PlanError::Superseded);
        };
        if now >= deadline {
            return Err(PlanError::Expired);
        }
        Ok(candidate)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const TARGET: KernelKind = KernelKind::SingBox;

    #[test]
    fn inline_confirmation_never_exposes_a_plan_or_outlives_its_owner() -> Result<(), PlanError> {
        let plans = Arc::new(Plans::<u32>::default());
        let ticket = plans.begin_work(TARGET, 1, 2)?.claim_inline()?;
        assert!(matches!(plans.claim(TARGET, 2), Err(PlanError::Busy)));
        assert!(plans.cancel(TARGET, 1)?);
        assert_eq!(ticket.admit(), Err(PlanError::Superseded));
        let old = plans.begin_work(TARGET, 3, 4)?.claim_inline()?;
        let new = plans.begin_work(TARGET, 3, 4)?.claim_inline()?;
        assert_eq!(old.admit(), Err(PlanError::Superseded));
        new.check()?;
        assert_eq!(
            new.admit_at(Instant::now() + PLAN_TTL),
            Err(PlanError::Expired)
        );
        plans
            .begin_background(TARGET, 5, 6)?
            .claim_inline()?
            .admit()?;
        assert!(!plans.cancel(TARGET, 5)?);
        Ok(())
    }

    #[test]
    fn background_refresh_never_evicts_a_user_operation() -> Result<(), PlanError> {
        let plans = Arc::new(Plans::<u32>::default());
        let background = plans.begin_background(TARGET, 1, 2)?;
        let user = plans.begin_work(TARGET, 3, 4)?;
        assert_eq!(background.publish(1), Err(PlanError::Superseded));
        let busy = || matches!(plans.begin_background(TARGET, 5, 6), Err(PlanError::Busy));
        assert!(busy());
        user.publish(2)?;
        assert!(busy());
        let claim = plans.claim(TARGET, 4)?;
        assert!(busy());
        assert_eq!(claim.admit()?, 2);
        plans.begin_background(TARGET, 5, 6)?.publish(3)?;
        assert_eq!(plans.take(TARGET, 6)?, 3);
        Ok(())
    }

    #[test]
    fn inspection_excludes_apply_and_preserves_the_review_deadline() -> Result<(), PlanError> {
        let plans = Arc::new(Plans::<u32>::default());
        let deadline = plans.begin_work(TARGET, 1, 2)?.publish(42)?;
        for _ in 0..2 {
            let read = plans.inspect(TARGET, 2)?;
            assert_eq!(read.candidate()?, &42);
            assert!(matches!(plans.claim(TARGET, 2), Err(PlanError::Busy)));
            assert!(matches!(plans.inspect(TARGET, 2), Err(PlanError::Busy)));
            assert_eq!(plans.take(TARGET, 2), Err(PlanError::Busy));
        }
        assert_eq!(plans.take_at(TARGET, 2, deadline), Err(PlanError::Expired));
        plans.begin_work(TARGET, 3, 4)?.publish(43)?;
        drop(plans.inspect(TARGET, 4)?);
        assert_eq!(plans.claim(TARGET, 4)?.admit()?, 43);
        Ok(())
    }

    #[test]
    fn inspection_never_revives_cancelled_expired_or_replaced_plans() -> Result<(), PlanError> {
        let plans = Arc::new(Plans::<u32>::default());
        for expire in [true, false] {
            let deadline = plans.begin_work(TARGET, 1, 2)?.publish(42)?;
            let read = plans.inspect(TARGET, 2)?;
            if expire {
                assert!(plans.expire(TARGET, 2, deadline)?);
            } else {
                assert!(plans.cancel(TARGET, 1)?);
            }
            assert_eq!(read.candidate(), Err(PlanError::Superseded));
            drop(read);
            assert_eq!(plans.take(TARGET, 2), Err(PlanError::Superseded));
        }
        plans.begin_work(TARGET, 1, 2)?.publish(42)?;
        let old = plans.inspect(TARGET, 2)?;
        plans.begin_work(TARGET, 1, 2)?.publish(43)?;
        let new = plans.claim(TARGET, 2)?;
        assert_eq!(old.candidate(), Err(PlanError::Superseded));
        drop(old);
        assert_eq!(new.admit()?, 43);
        Ok(())
    }

    #[test]
    fn queued_picker_cannot_supersede_a_later_delivery() -> Result<(), PlanError> {
        let plans = Arc::new(Plans::<u32, &str>::default());
        for cancelled in [true, false] {
            let queued = plans.begin_preview(TARGET, 1)?;
            let active = queued.observer();
            let (send, receive) = std::sync::mpsc::channel();
            let worker = std::thread::spawn(move || receive.recv().is_ok() && active());
            plans.begin_work(TARGET, 2, 3)?.publish(42)?;
            if cancelled {
                drop(queued);
            } else {
                assert_eq!(queued.preview("old"), Err(PlanError::Superseded));
            }
            send.send(()).map_err(|_e| PlanError::Unavailable)?;
            assert!(!worker.join().map_err(|_e| PlanError::Unavailable)?);
            assert_eq!(plans.claim(TARGET, 3)?.admit()?, 42);
        }
        let pending = plans.begin_preview(TARGET, 4)?;
        let active = pending.observer();
        drop(pending);
        assert!(!active());
        assert!(!plans.cancel(TARGET, 4)?);
        plans.begin_preview(TARGET, 5)?.preview("fresh")?;
        assert_eq!(plans.approve(TARGET, 5, 6)?.1, "fresh");
        Ok(())
    }

    #[test]
    fn abandoned_approval_cannot_publish_from_queue_or_during_check() -> Result<(), PlanError> {
        let plans = Arc::new(Plans::<Arc<()>, &str>::default());
        for queued in [true, false] {
            plans.begin_preview(TARGET, 1)?.preview("draft")?;
            let (owner, draft) = plans.approve_work(TARGET, 1, 2)?;
            assert_eq!(draft, "draft");
            let active = owner.observer();
            let (send, wait) = std::sync::mpsc::channel();
            let (start, started) = std::sync::mpsc::channel();
            let worker = std::thread::spawn(move || -> Result<_, PlanError> {
                if queued {
                    wait.recv().map_err(|_e| PlanError::Unavailable)?;
                    assert!(!active());
                    return Ok(None);
                }
                assert!(active());
                let lease = Arc::new(());
                start
                    .send(Arc::downgrade(&lease))
                    .map_err(|_e| PlanError::Unavailable)?;
                wait.recv().map_err(|_e| PlanError::Unavailable)?;
                assert!(!active());
                Ok(Some(lease))
            });
            let held = if queued {
                None
            } else {
                Some(started.recv().map_err(|_e| PlanError::Unavailable)?)
            };
            drop(owner);
            assert!(plans.claim(TARGET, 2).is_err());
            plans.begin_work(TARGET, 3, 4)?.publish(Arc::new(()))?;
            send.send(()).map_err(|_e| PlanError::Unavailable)?;
            drop(worker.join().map_err(|_e| PlanError::Unavailable)??);
            assert!(held.is_none_or(|lease| lease.upgrade().is_none()));
            assert!(plans.claim(TARGET, 2).is_err());
            drop(plans.claim(TARGET, 4)?.admit()?);
        }
        Ok(())
    }

    #[test]
    fn moving_material_keeps_original_cancellation_and_ownership() -> Result<(), PlanError> {
        let plans = Arc::new(Plans::<String>::default());
        plans.begin_work(TARGET, 1, 2)?.publish("first".into())?;
        let (first, cancelled) = plans.claim(TARGET, 2)?.split();
        assert_eq!(first.into_bytes(), b"first");
        assert!(plans.cancel(TARGET, 1)?);
        assert_eq!(cancelled.admit(), Err(PlanError::Superseded));
        plans.begin_work(TARGET, 1, 2)?.publish("second".into())?;
        let (_, replaced) = plans.claim(TARGET, 2)?.split();
        plans.begin_work(TARGET, 1, 2)?.publish("third".into())?;
        assert_eq!(replaced.check(), Err(PlanError::Superseded));
        drop(replaced);
        let (third, current) = plans.claim(TARGET, 2)?.split();
        assert_eq!(third, "third");
        assert_eq!(plans.claim(TARGET, 2).err(), Some(PlanError::Busy));
        current.admit()?;
        assert!(!plans.cancel(TARGET, 1)?);
        Ok(())
    }

    #[test]
    fn verification_remains_cancellable_until_atomic_admission() -> Result<(), PlanError> {
        let plans = Arc::new(Plans::<u32, &str>::default());
        let native = plans.begin(TARGET, 1)?;
        let work = plans.begin_work(TARGET, 2, 3)?;
        assert_eq!(plans.preview(native, "late"), Err(PlanError::Superseded));
        work.publish(42)?;
        let old = plans.claim(TARGET, 3)?;
        old.check()?;
        assert_eq!(*old.candidate(), 42);
        assert_eq!(plans.claim(TARGET, 3).err(), Some(PlanError::Busy));
        let fresh = plans.begin(TARGET, 4)?;
        plans.preview(fresh, "native")?;
        assert_eq!(old.check(), Err(PlanError::Superseded));
        assert_eq!(old.admit(), Err(PlanError::Superseded));
        let (check, _) = plans.approve(TARGET, 4, 5)?;
        plans.publish(check, 63)?;
        let checked = plans.claim(TARGET, 5)?;
        assert!(plans.cancel(TARGET, 4)?);
        assert_eq!(checked.check(), Err(PlanError::Superseded));
        assert_eq!(checked.admit(), Err(PlanError::Superseded));
        let end = plans.begin_work(TARGET, 6, 7)?.publish(1)?;
        let (payload, expiring) = plans.claim(TARGET, 7)?.split();
        assert_eq!(payload, 1);
        assert_eq!(expiring.check_at(end), Err(PlanError::Expired));
        assert_eq!(expiring.admit_at(end), Err(PlanError::Expired));
        plans.begin_work(TARGET, 8, 9)?.publish(2)?;
        drop(plans.claim(TARGET, 9)?);
        assert!(!plans.cancel(TARGET, 9)?);
        plans.begin_work(TARGET, 10, 11)?.publish(3)?;
        assert_eq!(plans.claim(TARGET, 11)?.admit()?, 3);
        assert!(!plans.cancel(TARGET, 10)?);
        Ok(())
    }

    #[test]
    fn dropped_future_cancels_only_its_own_workers_and_never_publishes_by_ticket(
    ) -> Result<(), PlanError> {
        let plans = Arc::new(Plans::<u32>::default());
        let abandoned = plans.begin_work(TARGET, 1, 2)?;
        let interrupted = abandoned.observer();
        assert!(interrupted());
        drop(abandoned);
        assert!(!interrupted());
        assert!(!plans.cancel(TARGET, 1)?);
        let old = plans.begin_work(TARGET, 3, 4)?;
        let stale = old.observer();
        let new = plans.begin_work(TARGET, 5, 6)?;
        let active = new.observer();
        assert!(!stale());
        assert_eq!(old.publish(1), Err(PlanError::Superseded));
        assert!(active());
        assert!(plans.begin_work(TARGET, 5, 5).is_err());
        new.publish(2)?;
        assert!(!active());
        assert_eq!(plans.take(TARGET, 5), Err(PlanError::Superseded));
        assert_eq!(plans.take(TARGET, 6)?, 2);
        let cancelled = plans.begin_work(TARGET, 7, 8)?;
        assert!(plans.cancel(TARGET, 7)?);
        assert_eq!(cancelled.publish(3), Err(PlanError::Superseded));
        Ok(())
    }

    #[test]
    fn supersession_cancellation_and_one_shot_admission() -> Result<(), PlanError> {
        let plans = Plans::<_>::default();
        let a = plans.begin(TARGET, 1)?;
        assert_eq!(plans.take(TARGET, 1), Err(PlanError::Busy));
        let b = plans.begin(TARGET, 2)?;
        assert!(!plans.active(&a));
        assert_eq!(plans.publish(a, "a"), Err(PlanError::Superseded));
        assert!(plans.cancel(TARGET, 2)?);
        let c = plans.begin(TARGET, 3)?;
        assert_eq!(plans.publish(b, "b"), Err(PlanError::Superseded));
        assert!(!plans.cancel(TARGET, 2)?);
        assert!(plans.active(&c));
        plans.publish(c, "c")?;
        assert_eq!(
            plans.take(KernelKind::Mihomo, 3),
            Err(PlanError::Superseded)
        );
        assert_eq!(plans.take(TARGET, 3)?, "c");
        assert_eq!(plans.take(TARGET, 3), Err(PlanError::Superseded));
        Ok(())
    }

    #[test]
    fn late_timer_cannot_evict_new_plan_and_take_checks_its_own_deadline() -> Result<(), PlanError>
    {
        let now = Instant::now();
        let plans = Plans::<_>::default();
        let a = plans.begin(TARGET, 1)?;
        let deadline = plans.publish_at(a, 1, now)?;
        assert!(!plans.expire(TARGET, 1, now)?);
        let b = plans.begin(TARGET, 2)?;
        assert!(!plans.expire(TARGET, 1, deadline)?);
        let end = plans.publish_at(b, 2, deadline)?;
        assert_eq!(plans.take_at(TARGET, 2, end), Err(PlanError::Expired));
        let c = plans.begin(TARGET, 3)?;
        plans.publish_at(c, 3, now)?;
        assert!(plans.expire(TARGET, 3, deadline)?);
        assert_eq!(plans.take(TARGET, 3), Err(PlanError::Superseded));
        Ok(())
    }

    #[test]
    fn approval_exchanges_the_draft_for_a_distinct_single_use_plan() -> Result<(), PlanError> {
        let plans = Plans::<u32, &str>::default();
        let a = plans.begin(TARGET, 1)?;
        let deadline = plans.preview(a, "snapshot")?;
        assert_eq!(plans.take(TARGET, 1), Err(PlanError::Busy));
        assert!(plans.approve(TARGET, 1, 1).is_err());
        let (check, draft) = plans.approve(TARGET, 1, 2)?;
        assert_eq!(draft, "snapshot");
        assert!(plans.approve(TARGET, 1, 3).is_err());
        assert!(plans.active(&check));
        let end = plans.publish(check, 42)?;
        assert!(!plans.expire(TARGET, 1, end.max(deadline))?);
        assert_eq!(plans.take(TARGET, 1), Err(PlanError::Superseded));
        assert_eq!(plans.take(TARGET, 2)?, 42);
        Ok(())
    }

    #[test]
    fn expired_or_cancelled_drafts_cannot_publish_even_during_check() -> Result<(), PlanError> {
        let plans = Plans::<u32, &str>::default();
        let a = plans.begin(TARGET, 1)?;
        let deadline = plans.preview(a, "first")?;
        assert_eq!(
            plans.approve_at(TARGET, 1, 2, deadline).err(),
            Some(PlanError::Expired)
        );
        for cancel_after_publish in [false, true] {
            let b = plans.begin(TARGET, 3)?;
            plans.preview(b, "second")?;
            let (check, _) = plans.approve(TARGET, 3, 4)?;
            if cancel_after_publish {
                plans.publish(check, 0)?;
                assert!(plans.cancel(TARGET, 3)?);
            } else {
                assert!(plans.cancel(TARGET, 3)?);
                assert!(!plans.active(&check));
                assert_eq!(plans.publish(check, 0), Err(PlanError::Superseded));
            }
            assert_eq!(plans.take(TARGET, 4), Err(PlanError::Superseded));
        }
        Ok(())
    }
}
