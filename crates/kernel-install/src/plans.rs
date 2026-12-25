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

struct Entry<T> {
    id: u128,
    owner: Arc<()>,
    ready: Option<(Instant, T)>,
}

pub struct Plans<T>(Mutex<BTreeMap<KernelKind, Entry<T>>>);

impl<T> Default for Plans<T> {
    fn default() -> Self {
        Self(Mutex::default())
    }
}

impl<T> Plans<T> {
    /// Replace the old intent before starting work. In particular, never hold
    /// the map lock during a filesystem cleanup, a download or a self-check.
    pub fn begin(&self, target: KernelKind, id: u128) -> Result<Preparation, PlanError> {
        let owner = Arc::new(());
        let entry = Entry {
            id,
            owner: Arc::clone(&owner),
            ready: None,
        };
        let displaced = self
            .0
            .lock()
            .map_err(|_error| PlanError::Unavailable)?
            .insert(target, entry);
        drop(displaced);
        Ok(Preparation { target, id, owner })
    }

    #[must_use]
    pub fn active(&self, operation: &Preparation) -> bool {
        self.0.lock().is_ok_and(|plans| {
            plans.get(&operation.target).is_some_and(|entry| {
                entry.ready.is_none() && Arc::ptr_eq(&entry.owner, &operation.owner)
            })
        })
    }

    /// Only a completed preview gets an idle deadline. A slow transfer does
    /// not consume the user's time to inspect it.
    pub fn publish(&self, operation: Preparation, candidate: T) -> Result<Instant, PlanError> {
        self.publish_at(operation, candidate, Instant::now())
    }

    fn publish_at(
        &self,
        operation: Preparation,
        candidate: T,
        now: Instant,
    ) -> Result<Instant, PlanError> {
        let deadline = now.checked_add(PLAN_TTL).ok_or(PlanError::Expired)?;
        let mut plans = self.0.lock().map_err(|_error| PlanError::Unavailable)?;
        let entry = plans
            .get_mut(&operation.target)
            .filter(|entry| entry.id == operation.id && Arc::ptr_eq(&entry.owner, &operation.owner))
            .ok_or(PlanError::Superseded)?;
        entry.ready = Some((deadline, candidate));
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
        if !plans.get(&target).is_some_and(|entry| {
            entry.id == id
                && now.is_none_or(|clock| {
                    entry
                        .ready
                        .as_ref()
                        .is_some_and(|(deadline, _)| clock >= *deadline)
                })
        }) {
            return Ok(false);
        }
        let removed = plans.remove(&target);
        drop(plans);
        Ok(removed.is_some())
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
        if entry.ready.is_none() {
            return Err(PlanError::Busy);
        }
        let entry = plans.remove(&target);
        drop(plans);
        let (deadline, candidate) = entry
            .and_then(|removed| removed.ready)
            .ok_or(PlanError::Superseded)?;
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
    fn supersession_cancellation_and_one_shot_admission() -> Result<(), PlanError> {
        let plans = Plans::default();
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
        let plans = Plans::default();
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
}
