//! Rolling limits survive GUI restarts, profile changes and binary upgrades.
//! The owner waits outside lifecycle locks and charges the slot at admission,
//! immediately before the retry. An interrupted admission remains charged.
use super::{invalid, Store};
use std::{
    io,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use zephyr_kernel::{
    recovery::{Journal, Resume, Run, Stage},
    KernelKind,
};

const MINUTE: u64 = 60_000;
const DAY: u64 = 24 * 60 * MINUTE;
const DAILY_LIMIT: usize = 10;
const BURST: usize = 3;
const PENDING: &str = "retry-pending.v1";

/// No route from a probe or candidate exit to ordinary self-healing. Helpers
/// may retry only on fresh demand, never from an exit timer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetryRole {
    Primary,
    HelperDemand,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Limit {
    Minute,
    Day,
}

pub struct Retry {
    installation: (u64, u64),
    slot: String,
    run: Run,
    revision: u64,
    previous: Option<(u64, Run)>,
    due: Instant,
}

impl Retry {
    #[must_use]
    pub const fn due(&self) -> Instant {
        self.due
    }
}

fn millis() -> io::Result<u64> {
    let elapsed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(io::Error::other)?;
    u64::try_from(elapsed.as_millis()).map_err(io::Error::other)
}

struct History(Vec<(u64, Run)>);

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Pending {
    installation: (u64, u64),
    slot: String,
    revision: u64,
    run: Run,
    stamp: u64,
}

impl History {
    fn recent(&self, now: u64) -> usize {
        self.0
            .iter()
            .rev()
            .take_while(|(t, _)| now - t < MINUTE)
            .count()
    }

    fn limit(&self, now: u64) -> Option<Limit> {
        if self.0.len() >= DAILY_LIMIT {
            Some(Limit::Day)
        } else if self.recent(now) >= BURST {
            Some(Limit::Minute)
        } else {
            None
        }
    }
}

impl Store {
    pub(super) fn reconcile_retry(&mut self) -> io::Result<()> {
        let Some(data) = self.read_slot(PENDING)? else {
            return Ok(());
        };
        let pending: Pending = serde_json::from_slice(&data).map_err(|_bad| invalid())?;
        if pending.installation != super::identity(&self.owner)?
            || pending.slot.is_empty()
            || pending.slot == PENDING
        {
            return Err(invalid());
        }
        let journal = self.read()?;
        if journal.revision() != pending.revision
            || journal.resume() != Resume::Normal
            || self.stop_requested()?
        {
            return Err(invalid());
        }
        let mut history = self.history(&pending.slot, pending.run, pending.stamp)?;
        if !history.0.contains(&(pending.stamp, pending.run)) {
            if history.limit(pending.stamp).is_some() {
                return Err(invalid());
            }
            history.0.push((pending.stamp, pending.run));
            history.0.sort_unstable_by_key(|(stamp, _)| *stamp);
            let bytes = serde_json::to_vec(&history.0).map_err(|_encoding| invalid())?;
            self.replace(&pending.slot, &bytes)?;
        }
        self.remove_slot(PENDING)
    }

    fn history(&self, slot: &str, run: Run, now: u64) -> io::Result<History> {
        let Some(data) = self.read_slot(slot)? else {
            return Ok(History(Vec::new()));
        };
        let mut list: Vec<(u64, Run)> = serde_json::from_slice(&data).map_err(|_bad| invalid())?;
        if list.len() > DAILY_LIMIT
            || !list.is_sorted_by_key(|(t, _)| *t)
            || list.iter().any(|&(t, previous)| t > now || previous == run)
        {
            // A reversed clock is not evidence that a slot has expired.
            return Err(invalid());
        }
        list.retain(|&(t, _)| now - t < DAY);
        Ok(History(list))
    }

    /// Call only for an owned unexpected, retryable exit. During handoff or
    /// observation the transaction is the sole recovery owner.
    pub fn retry(
        &self,
        kind: KernelKind,
        role: RetryRole,
        run: Run,
    ) -> io::Result<Result<Retry, Limit>> {
        self.schedule(kind, role, run, millis()?, Instant::now())
    }

    fn schedule(
        &self,
        kind: KernelKind,
        role: RetryRole,
        run: Run,
        now: u64,
        clock: Instant,
    ) -> io::Result<Result<Retry, Limit>> {
        let journal = self.read()?;
        if journal.resume() != Resume::Normal || self.stop_requested()? {
            return Err(invalid());
        }
        let role_name = match role {
            RetryRole::Primary => {
                if !owns_primary(&journal, run) {
                    return Err(invalid());
                }
                "primary"
            }
            RetryRole::HelperDemand => "helper",
        };
        let slot = format!("retry-{}-{role_name}.v1", kind.id());
        let history = self.history(&slot, run, now)?;
        if let Some(limit) = history.limit(now) {
            return Ok(Err(limit));
        }
        let delay = Duration::from_secs(1 << history.recent(now));
        Ok(Ok(Retry {
            installation: super::identity(&self.owner)?,
            slot,
            run,
            revision: journal.revision(),
            previous: history.0.last().copied(),
            due: clock + delay,
        }))
    }

    /// Consume a ticket once. The supervisor must also guard live ownership,
    /// user stop, network generation and (for a helper) continued demand.
    pub fn charge(&mut self, ticket: Retry) -> io::Result<()> {
        self.reconcile_retry()?;
        self.admit(ticket, millis()?, Instant::now())
    }

    fn admit(&mut self, ticket: Retry, now: u64, clock: Instant) -> io::Result<()> {
        let journal = self.read()?;
        if clock < ticket.due
            || clock.duration_since(ticket.due) > Duration::from_secs(30)
            || ticket.installation != super::identity(&self.owner)?
            || journal.revision() != ticket.revision
            || journal.resume() != Resume::Normal
            || self.stop_requested()?
        {
            return Err(invalid());
        }
        let mut history = self.history(&ticket.slot, ticket.run, now)?;
        if history.limit(now).is_some()
            || history.0.last().copied()
                != ticket
                    .previous
                    .filter(|(t, _)| now.saturating_sub(*t) < DAY)
        {
            return Err(invalid());
        }
        let pending = Pending {
            installation: ticket.installation,
            slot: ticket.slot.clone(),
            revision: ticket.revision,
            run: ticket.run,
            stamp: now,
        };
        let marker = serde_json::to_vec(&pending).map_err(|_encoding| invalid())?;
        self.replace(PENDING, &marker)?;
        history.0.push((now, ticket.run));
        let bytes = serde_json::to_vec(&history.0).map_err(|_encoding| invalid())?;
        self.replace(&ticket.slot, &bytes)?;
        self.remove_slot(PENDING)
    }
}

fn owns_primary(journal: &Journal, run: Run) -> bool {
    // Ordinary mihomo keeps its no-journal fast path. The desktop checks the
    // in-memory run even when there is no previous disruptive transaction.
    journal.active().is_none_or(|active| match active.stage {
        Stage::Stable => active.change.target.run == run,
        Stage::Restored(current) => current == run,
        Stage::Applying
        | Stage::Observing
        | Stage::Restoring(_)
        | Stage::RecoveryFailed
        | Stage::StartFailed => false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use KernelKind::{Mihomo, SingBox};
    use RetryRole::{HelperDemand, Primary};

    fn run(instance: u64) -> Run {
        Run {
            session: [7; 16],
            instance,
            apply: 1,
        }
    }

    fn ticket(store: &Store, instance: u64, now: u64, clock: Instant) -> io::Result<Retry> {
        store
            .schedule(SingBox, Primary, run(instance), now, clock)?
            .map_err(|_limit| invalid())
    }

    #[test]
    fn exponential_delay_exact_windows_and_independent_roles_across_reopens() -> io::Result<()> {
        let home = tempfile::tempdir()?;
        let clock = Instant::now();
        let mut first = 0;
        for i in 0..10 {
            let mut store = Store::acquire(home.path())?;
            let stamp = i / 3 * (MINUTE + 20_000) + i % 3 * 5000;
            let retry = ticket(&store, i, stamp, clock)?;
            let delay = Duration::from_secs(1 << (i % 3));
            assert_eq!(retry.due(), clock + delay);
            let at = stamp + delay.as_secs() * 1000;
            if i == 0 {
                first = at;
            }
            store.admit(retry, at, clock + delay)?;
            if i == 2 {
                assert_eq!(
                    store
                        .schedule(SingBox, Primary, run(11), first + MINUTE - 1, clock)?
                        .err(),
                    Some(Limit::Minute)
                );
                assert!(store
                    .schedule(SingBox, Primary, run(11), first + MINUTE, clock)?
                    .is_ok());
                assert!(store.schedule(Mihomo, Primary, run(11), at, clock)?.is_ok());
                assert!(store
                    .schedule(SingBox, HelperDemand, run(11), at, clock)?
                    .is_ok());
            }
        }
        let store = Store::acquire(home.path())?;
        assert_eq!(
            store
                .schedule(SingBox, Primary, run(11), first + DAY - 1, clock)?
                .err(),
            Some(Limit::Day)
        );
        assert!(store
            .schedule(SingBox, Primary, run(11), first + DAY, clock)?
            .is_ok());
        Ok(())
    }

    #[test]
    fn tickets_are_local_and_a_long_sleep_requires_fresh_reconciliation() -> io::Result<()> {
        let home = tempfile::tempdir()?;
        let second = tempfile::tempdir()?;
        let mut store = Store::acquire(home.path())?;
        let mut other = Store::acquire(second.path())?;
        let clock = Instant::now();
        let local = ticket(&store, 1, 0, clock)?;
        let due = local.due();
        assert!(other.admit(local, 1000, due).is_err());
        let expired = ticket(&store, 1, 0, clock)?;
        assert!(store
            .admit(expired, 32_000, due + Duration::from_secs(31))
            .is_err());
        Ok(())
    }

    #[test]
    fn concurrent_stop_vetoes_sleeping_ticket_before_the_writer_reconciles() -> io::Result<()> {
        let home = tempfile::tempdir()?;
        let mut store = Store::acquire(home.path())?;
        let stopped = store.update(&Journal::default(), Journal::stop)?;
        let running = store.update(&stopped, Journal::start_after_stop)?;
        let clock = Instant::now();
        let pending = ticket(&store, 1, 0, clock)?;
        Store::request_stop(home.path())?;
        assert_eq!(store.read()?, running);
        assert!(store
            .admit(pending, 1000, clock + Duration::from_secs(1))
            .is_err());
        assert!(ticket(&store, 2, 1000, clock).is_err());
        assert!(store
            .read_slot(&format!("retry-{}-primary.v1", SingBox.id()))?
            .is_none());
        Ok(())
    }

    #[test]
    fn stop_duplicate_exit_clock_reversal_and_early_admission_cannot_retry() -> io::Result<()> {
        let home = tempfile::tempdir()?;
        let clock = Instant::now();
        let mut store = Store::acquire(home.path())?;
        let early = ticket(&store, 1, 0, clock)?;
        assert!(store.admit(early, 0, clock).is_err());
        let ready = ticket(&store, 1, 0, clock)?;
        let duplicate = ticket(&store, 1, 0, clock)?;
        let due = ready.due();
        store.admit(ready, 1000, due)?;
        assert!(store.admit(duplicate, 1001, due).is_err());
        assert!(ticket(&store, 2, 999, due).is_err());
        let pending = ticket(&store, 2, 1001, due)?;
        store.update(&Journal::default(), Journal::stop)?;
        assert!(store
            .admit(pending, 3001, due + Duration::from_secs(2))
            .is_err());
        assert!(ticket(&store, 3, 5000, clock).is_err());
        Ok(())
    }

    #[test]
    fn pending_charge_is_reconciled_idempotently_on_reopen() -> io::Result<()> {
        let home = tempfile::tempdir()?;
        let clock = Instant::now();
        let store = Store::acquire(home.path())?;
        let retry = ticket(&store, 1, 0, clock)?;
        let pending = Pending {
            installation: retry.installation,
            slot: retry.slot.clone(),
            revision: retry.revision,
            run: retry.run,
            stamp: 1000,
        };
        let marker = serde_json::to_vec(&pending).map_err(|_encoding| invalid())?;
        let mut store = store;
        store.replace(PENDING, &marker)?;
        drop(store);
        let reopened = Store::acquire(home.path())?;
        let data = reopened.read_slot(&retry.slot)?.ok_or_else(invalid)?;
        let history: Vec<(u64, Run)> = serde_json::from_slice(&data).map_err(|_bad| invalid())?;
        assert_eq!(history, vec![(1000, retry.run)]);
        assert!(reopened.read_slot(PENDING)?.is_none());
        drop(reopened);
        let reopened = Store::acquire(home.path())?;
        assert!(reopened.read_slot(PENDING)?.is_none());
        Ok(())
    }
}
