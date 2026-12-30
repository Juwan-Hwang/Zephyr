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
    role: RetryRole,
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

// Bind both halves of helper recovery to the leased build's installation.
// Never take a caller-supplied history directory or charge a primary ticket.
#[cfg(feature = "singbox")]
impl crate::VerifiedBuild {
    pub fn helper_retry(&self, failed: Run) -> io::Result<Result<Retry, Limit>> {
        Store::acquire(&self.root)?.retry(self.identity().kind, RetryRole::HelperDemand, failed)
    }

    pub fn charge_helper_retry(&self, ticket: Retry) -> io::Result<()> {
        if ticket.role != RetryRole::HelperDemand
            || ticket.slot != format!("retry-{}-helper.v1", self.identity().kind.id())
        {
            return Err(invalid());
        }
        Store::acquire(&self.root)?.charge(ticket)
    }
}

impl Store {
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
            role,
            slot,
            run,
            revision: journal.revision(),
            previous: history.0.last().copied(),
            due: clock + delay,
        }))
    }

    /// Persist the sole restart owner before charging. The charge is the
    /// last write before returning launch authority. If either write fails
    /// the caller has no authority to spawn, even on an ambiguous fsync.
    pub fn charge_restart(&mut self, ticket: Retry, run: Run) -> io::Result<Journal> {
        self.admit_restart(ticket, run, millis()?, Instant::now())
    }

    fn admit_restart(
        &mut self,
        ticket: Retry,
        run: Run,
        now: u64,
        clock: Instant,
    ) -> io::Result<Journal> {
        if ticket.role != RetryRole::Primary {
            return Err(invalid());
        }
        let (journal, bytes) = self.debit(&ticket, now, clock)?;
        self.require_retired()?;
        let claimed = self.update(&journal, |j| j.claim_restart(ticket.run, run))?;
        self.replace(&ticket.slot, &bytes)?;
        Ok(claimed)
    }

    /// Helpers and ordinary runs have no disruptive primary transaction.
    pub fn charge(&mut self, ticket: Retry) -> io::Result<()> {
        self.admit(ticket, millis()?, Instant::now())
    }

    fn admit(&mut self, ticket: Retry, now: u64, clock: Instant) -> io::Result<()> {
        let (journal, bytes) = self.debit(&ticket, now, clock)?;
        if ticket.role == RetryRole::Primary && journal.active().is_some() {
            return Err(invalid());
        }
        self.replace(&ticket.slot, &bytes)
    }

    fn debit(&self, ticket: &Retry, now: u64, clock: Instant) -> io::Result<(Journal, Vec<u8>)> {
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
        history.0.push((now, ticket.run));
        let bytes = serde_json::to_vec(&history.0).map_err(|_encoding| invalid())?;
        Ok((journal, bytes))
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
        | Stage::Publishing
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
    fn restart_interruptions_preserve_the_charge_and_require_repair(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use crate::recovery::SealedSnapshot;
        use zephyr_kernel::recovery::{Change, Observation, Snapshot};
        let clock = Instant::now();
        for charged in [false, true] {
            let home = tempfile::tempdir()?;
            let mut store = Store::acquire(home.path())?;
            let target = Snapshot {
                id: [1; 16],
                run: run(2),
            };
            let change = Change {
                operation: 1,
                target,
            };
            let image = SealedSnapshot::seal(&[1; 32], target.id, vec![1])?;
            let pending = store.reserve(&store.read()?, change, None, &[image])?;
            let applying = store.update(&pending, |j| j.apply(change, None))?;
            let observing = store.update(&applying, |j| j.verified(change))?;
            let mut samples = Observation::new(change, clock);
            samples.sample(change, clock + Duration::from_secs(10), true)?;
            let stable = store.update(&observing, |j| j.promote(&samples))?;
            let permit = ticket(&store, 2, 0, clock)?;
            let slot = permit.slot.clone();
            let due = permit.due();
            assert!(store
                .admit(ticket(&store, 2, 0, clock)?, 1000, due)
                .is_err());
            if charged {
                store.admit_restart(permit, run(4), 1000, due)?;
            } else {
                store.update(&stable, |j| j.claim_restart(target.run, run(4)))?;
            }
            drop(store);
            for _ in 0..2 {
                let (writer, journal) = Store::startup(home.path())?.ok_or_else(invalid)?;
                assert_eq!(journal.resume(), Resume::Repair);
                assert!(ticket(&writer, 2, 2000, due).is_err());
                let bytes = writer.read_slot(&slot)?;
                assert_eq!(bytes.is_some(), charged);
                if let Some(data) = bytes {
                    let entries: Vec<(u64, Run)> = serde_json::from_slice(&data)?;
                    assert_eq!(entries, [(1000, target.run)]);
                }
            }
        }
        Ok(())
    }
}
