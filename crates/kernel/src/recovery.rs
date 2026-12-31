//! Durable handoff state. Snapshot IDs are random references into a separate
//! private store. No paths, profile text or control credentials belong here.
//! Persist each returned state before performing the corresponding side effect.
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::time::{Duration, Instant};

#[cfg(test)]
mod tests;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Run {
    pub session: [u8; 16],
    pub instance: u64,
    pub apply: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Snapshot {
    pub id: [u8; 16],
    pub run: Run,
}

/// The snapshot owns the conditional before/after values for the fields
/// touched by this operation. Never restore an entire settings document.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Change {
    pub operation: u64,
    pub target: Snapshot,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Stage {
    Applying,
    Observing,
    /// A bundled trial passed observation, but its ordinary file is not
    /// acknowledged yet. Neither extension retry nor rollback owns this run.
    Publishing,
    Stable,
    Restoring(Run),
    Restored(Run),
    RecoveryFailed,
    StartFailed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Transition {
    pub change: Change,
    /// May be an unproven intermediate generation during A -> B -> C.
    pub displaced: Option<Snapshot>,
    /// Always A in that example. Retain it after promotion for one bounded
    /// recovery if the stable target subsequently enters a crash loop.
    pub fallback: Option<Snapshot>,
    pub stage: Stage,
    /// Allocated before charging a stable restart. Also retain failed
    /// restore generations, even if the process never reached publication.
    #[serde(default)]
    attempted: Option<Run>,
}

impl Transition {
    fn uses_run(&self, run: Run) -> bool {
        self.change.target.run == run
            || self.displaced.is_some_and(|s| s.run == run)
            || self.fallback.is_some_and(|s| s.run == run)
    }

    // A new apply number on the same process can prove a signal, never a
    // recovery launch. Instance revisions increase within each app session.
    fn fresh_process(&self, run: Run) -> bool {
        [Some(self.change.target), self.displaced, self.fallback]
            .into_iter()
            .flatten()
            .all(|s| s.run.session != run.session || s.run.instance < run.instance)
    }

    /// A stop can land between spawn and publication. The in-memory slot
    /// then lags behind the journal, including any attempted restore.
    pub fn next_launch_instance(&self, proposed: Run) -> Result<u64, Error> {
        let recovery = match self.stage {
            Stage::Restoring(run) | Stage::Restored(run) => Some(run),
            Stage::Applying
            | Stage::Observing
            | Stage::Publishing
            | Stage::Stable
            | Stage::RecoveryFailed
            | Stage::StartFailed => None,
        };
        [
            Some(self.change.target.run),
            self.displaced.map(|s| s.run),
            self.fallback.map(|s| s.run),
            recovery,
            self.attempted,
        ]
        .into_iter()
        .flatten()
        .filter(|r| r.session == proposed.session)
        .try_fold(proposed.instance, |next, retired| {
            Ok(next.max(retired.instance.checked_add(1).ok_or(Error::Invalid)?))
        })
    }

    fn conflicts(&self, target: Snapshot) -> bool {
        self.uses_run(target.run)
            || matches!(self.stage, Stage::Restoring(run) | Stage::Restored(run)
                if run == target.run)
            || self.change.target.id == target.id
            || self.displaced.is_some_and(|s| s.id == target.id)
            || self.fallback.is_some_and(|s| s.id == target.id)
    }

    fn valid(&self) -> bool {
        if let Some(run) = self.attempted {
            if !matches!(
                self.stage,
                Stage::Stable | Stage::Restored(_) | Stage::RecoveryFailed
            ) || !self.fresh_process(run)
                || matches!(self.stage, Stage::Restored(old)
                    if old.session == run.session && old.instance >= run.instance)
            {
                return false;
            }
        }
        let target = self.change.target;
        if [self.displaced, self.fallback]
            .into_iter()
            .flatten()
            .any(|s| s.id == target.id || s.run == target.run)
        {
            return false;
        }
        if let Some(old) = self.fallback {
            let Some(base) = self.displaced else {
                return false;
            };
            if (old.id == base.id) != (old.run == base.run) {
                return false;
            }
        }
        match self.stage {
            Stage::Restoring(run) | Stage::Restored(run) => {
                self.fallback.is_some() && self.fresh_process(run)
            }
            Stage::StartFailed => self.fallback.is_none(),
            Stage::Applying
            | Stage::Observing
            | Stage::Publishing
            | Stage::Stable
            | Stage::RecoveryFailed => true,
        }
    }

    /// Last verified owner of this transition. A restored snapshot keeps its
    /// original bytes but belongs to the new run. Check the journal's stop
    /// and reservation state separately before scheduling any work.
    #[must_use]
    pub fn current(&self) -> Option<Snapshot> {
        match self.stage {
            Stage::Observing | Stage::Stable => Some(self.change.target),
            Stage::Restored(run) => Some(Snapshot {
                run,
                ..self.fallback?
            }),
            Stage::Applying
            | Stage::Publishing
            | Stage::Restoring(_)
            | Stage::RecoveryFailed
            | Stage::StartFailed => None,
        }
    }

    fn stable(&self) -> Option<Snapshot> {
        if self.stage == Stage::Observing {
            self.fallback
        } else {
            self.current()
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Reservation {
    #[serde(default)]
    after_stop: bool,
    change: Change,
    base: Option<Snapshot>,
}

/// Preparing C must not destroy B's observation or A's recovery material.
/// On restart discard only the reservation, then reconcile the prior stage.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize)]
pub struct Journal {
    revision: u64,
    stopped: bool,
    prepared: Option<Reservation>,
    active: Option<Transition>,
}

impl<'de> Deserialize<'de> for Journal {
    fn deserialize<D: serde::Deserializer<'de>>(decoder: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Record {
            revision: u64,
            stopped: bool,
            prepared: Option<Reservation>,
            active: Option<Transition>,
        }
        let Record {
            revision,
            stopped,
            prepared,
            active,
        } = Record::deserialize(decoder)?;
        if active.is_some_and(|t| !t.valid())
            || prepared.is_some_and(|p| (p.after_stop && !stopped) || !valid_reservation(active, p))
        {
            return Err(serde::de::Error::custom(Error::Invalid));
        }
        Ok(Self {
            revision,
            stopped,
            prepared,
            active,
        })
    }
}

fn valid_reservation(active: Option<Transition>, pending: Reservation) -> bool {
    let target = pending.change.target;
    if pending.after_stop {
        return pending.base.is_none()
            && active.is_none_or(|t| {
                t.stage != Stage::Publishing
                    && !t.conflicts(target)
                    && t.next_launch_instance(target.run) == Ok(target.run.instance)
            });
    }
    if pending
        .base
        .is_some_and(|b| b.run == target.run || b.id == target.id)
    {
        return false;
    }
    active.is_none_or(|t| {
        t.attempted.is_none()
            && t.current().is_some()
            && pending.base == t.current()
            && !t.conflicts(target)
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    #[error("superseded kernel operation")]
    Stale,
    #[error("kernel recovery requires reconciliation")]
    Frozen,
    #[error("invalid kernel recovery record")]
    Invalid,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Resume {
    Stopped,
    Discard(Change),
    Normal,
    RollBack,
    VerifyTarget,
    VerifyRestore(Run),
    Repair,
}

impl Journal {
    #[must_use]
    pub const fn revision(&self) -> u64 {
        self.revision
    }

    #[must_use]
    pub const fn active(&self) -> Option<&Transition> {
        self.active.as_ref()
    }

    /// A restored process has a fresh run, but uses the original material.
    /// Keep every reference through stop until the host finishes retirement.
    /// The first reservation may hold the only reference to an ordinary run.
    #[must_use]
    pub fn snapshot_ids(&self) -> BTreeSet<[u8; 16]> {
        let mut ids = BTreeSet::new();
        if let Some(pending) = self.prepared {
            ids.insert(pending.change.target.id);
            ids.extend(pending.base.map(|snapshot| snapshot.id));
        }
        if let Some(active) = self.active {
            ids.insert(active.change.target.id);
            ids.extend(active.displaced.map(|snapshot| snapshot.id));
            ids.extend(active.fallback.map(|snapshot| snapshot.id));
        }
        ids
    }

    #[must_use]
    pub const fn resume(&self) -> Resume {
        if self.stopped {
            return Resume::Stopped;
        }
        if let Some(reservation) = self.prepared {
            return Resume::Discard(reservation.change);
        }
        match self.active {
            None => Resume::Normal,
            Some(t) if t.attempted.is_some() => Resume::Repair,
            Some(t) => match t.stage {
                Stage::Applying => Resume::RollBack,
                Stage::Observing => Resume::VerifyTarget,
                Stage::Restoring(run) => Resume::VerifyRestore(run),
                Stage::Stable | Stage::Restored(_) => Resume::Normal,
                Stage::Publishing | Stage::RecoveryFailed | Stage::StartFailed => Resume::Repair,
            },
        }
    }

    fn next(&self) -> Result<Self, Error> {
        let mut next = self.clone();
        next.revision = self.revision.checked_add(1).ok_or(Error::Invalid)?;
        Ok(next)
    }

    /// The caller supplies the confirmed base under admission locks. The first
    /// disruptive change can start from an ordinary, unjournaled mihomo run.
    pub fn prepare(&self, change: Change, base: Option<Snapshot>) -> Result<Self, Error> {
        if self.prepared.is_some() || self.stopped {
            return Err(Error::Frozen);
        }
        if self.active.is_some_and(|t| t.current().is_none()) {
            return Err(Error::Frozen);
        }
        let pending = Reservation {
            after_stop: false,
            change,
            base,
        };
        if !valid_reservation(self.active, pending) {
            return Err(Error::Stale);
        }
        let mut next = self.next()?;
        next.prepared = Some(pending);
        Ok(next)
    }

    /// Reserve an explicit launch only after the host verified an empty slot.
    /// A crash or cancellation before admission must leave the stop in force.
    pub fn prepare_after_stop(&self, change: Change) -> Result<Self, Error> {
        if !self.stopped || self.prepared.is_some() {
            return Err(Error::Frozen);
        }
        let pending = Reservation {
            after_stop: true,
            change,
            base: None,
        };
        if !valid_reservation(self.active, pending) {
            return Err(Error::Stale);
        }
        let mut next = self.next()?;
        next.prepared = Some(pending);
        Ok(next)
    }

    #[must_use]
    pub fn pending_start(&self) -> Option<Change> {
        self.prepared.filter(|p| p.after_stop).map(|p| p.change)
    }

    pub fn cancel(&self, change: Change) -> Result<Self, Error> {
        if self.prepared.map(|p| p.change) != Some(change) {
            return Err(Error::Stale);
        }
        let mut next = self.next()?;
        next.prepared = None;
        Ok(next)
    }

    pub fn apply(&self, change: Change, base: Option<Snapshot>) -> Result<Self, Error> {
        if self.prepared
            != Some(Reservation {
                after_stop: self.stopped,
                change,
                base,
            })
        {
            return Err(Error::Stale);
        }
        let mut next = self.cancel(change)?;
        let fallback = if self.stopped {
            next.stopped = false;
            None
        } else if let Some(active) = self.active {
            if base != active.current() {
                return Err(Error::Stale);
            }
            active.stable()
        } else {
            base
        };
        next.active = Some(Transition {
            change,
            displaced: base,
            fallback,
            stage: Stage::Applying,
            attempted: None,
        });
        Ok(next)
    }

    fn advance(&self, change: Change, from: Stage, to: Stage) -> Result<Self, Error> {
        let mut next = self.next()?;
        let active = next.active.as_mut().ok_or(Error::Stale)?;
        if self.stopped || active.change != change || active.stage != from {
            return Err(Error::Stale);
        }
        active.stage = to;
        Ok(next)
    }

    /// After readiness, choice restoration and conditional settings writes,
    /// before publishing the new session to readers.
    pub fn verified(&self, change: Change) -> Result<Self, Error> {
        self.advance(change, Stage::Applying, Stage::Observing)
    }

    pub fn promote(&self, window: &Observation) -> Result<Self, Error> {
        if window.result != Health::Stable {
            return Err(Error::Frozen);
        }
        self.advance(window.change, Stage::Observing, Stage::Stable)
    }

    /// Commit the promotion before retiring the predecessor file. Keep both
    /// snapshots until the ordinary path has been durably published.
    pub fn promote_ordinary(
        &self,
        window: &Observation,
        published: Snapshot,
    ) -> Result<Self, Error> {
        if self.resume() != Resume::VerifyTarget || window.change.target != published {
            return Err(Error::Stale);
        }
        if window.result != Health::Stable {
            return Err(Error::Frozen);
        }
        self.advance(window.change, Stage::Observing, Stage::Publishing)
    }

    /// Only the publisher of this exact delivery can release the journal.
    pub fn release_ordinary(&self, change: Change) -> Result<Self, Error> {
        if self.stopped {
            return Err(Error::Stale);
        }
        self.finish_publication(change)
    }

    /// Repair only the completed file transaction. A stop during publication
    /// still vetoes automatic startup after repair, even across a crash.
    pub fn finish_publication(&self, change: Change) -> Result<Self, Error> {
        let active = self.active.ok_or(Error::Stale)?;
        if self.prepared.is_some() || active.stage != Stage::Publishing || active.change != change {
            return Err(Error::Stale);
        }
        let mut next = self.next()?;
        next.active = None;
        Ok(next)
    }

    /// Explicitly return to the last verified snapshot. The caller has to
    /// prove both the live generation and the destination before retirement.
    /// A separate operation owns completion, including after an interruption.
    /// Keep the displaced target so its conditional edit can be reversed.
    pub fn undo(&self, change: Change, operation: u64, run: Run) -> Result<Self, Error> {
        let active = self.active.ok_or(Error::Stale)?;
        if self.prepared.is_some()
            || active.attempted.is_some()
            || active.fallback.is_none()
            || !matches!(active.stage, Stage::Stable | Stage::Observing)
            || change.operation == operation
            || change.target.run.session != run.session
            || !active.fresh_process(run)
        {
            return Err(Error::Stale);
        }
        let mut next = self.advance(change, active.stage, Stage::Restoring(run))?;
        next.active.as_mut().ok_or(Error::Stale)?.change.operation = operation;
        Ok(next)
    }

    /// Claim the sole recovery attempt. A stable crash loop can use the
    /// previous snapshot only after the host rechecks intent and protection.
    pub fn restore(&self, change: Change, run: Run, crash_loop: bool) -> Result<Self, Error> {
        let active = self.active.ok_or(Error::Stale)?;
        let allowed = if crash_loop {
            active.stage == Stage::Stable
        } else {
            matches!(active.stage, Stage::Applying | Stage::Observing)
        };
        if !allowed
            || active.attempted.is_some()
            || !active.fresh_process(run)
            || self.prepared.is_some_and(|p| {
                p.change.target.run.session == run.session
                    && p.change.target.run.instance >= run.instance
            })
        {
            return Err(Error::Stale);
        }
        let stage = if active.fallback.is_some() {
            Stage::Restoring(run)
        } else if crash_loop {
            Stage::RecoveryFailed
        } else {
            Stage::StartFailed
        };
        let mut next = self.advance(change, active.stage, stage)?;
        next.prepared = None;
        Ok(next)
    }

    /// Resume an interrupted restore only after the host has proved the old
    /// process is gone. The retry belongs to the same transaction and keeps
    /// its original fallback. An in-session failure must finish as failed.
    pub fn resume_restore(&self, change: Change, retired: Run, run: Run) -> Result<Self, Error> {
        let active = self.active.ok_or(Error::Stale)?;
        if retired.session == run.session || !active.fresh_process(run) {
            return Err(Error::Stale);
        }
        self.advance(change, Stage::Restoring(retired), Stage::Restoring(run))
    }

    /// Write the intended run before debiting the budget. A crash on either
    /// side of the debit requires explicit repair, never an uncharged spawn
    /// or an automatic retry of an already consumed exit.
    pub fn claim_restart(&self, previous: Run, run: Run) -> Result<Self, Error> {
        let active = self.active.ok_or(Error::Stale)?;
        if self.resume() != Resume::Normal
            || active.current().map(|s| s.run) != Some(previous)
            || active.next_launch_instance(run)? != run.instance
        {
            return Err(Error::Stale);
        }
        let mut next = self.next()?;
        next.active.as_mut().ok_or(Error::Stale)?.attempted = Some(run);
        Ok(next)
    }

    /// After a verified restart of the exact stable material, move ownership
    /// to the new process. A restored run stays restored: a subsequent crash
    /// cannot re-arm the fallback and cause a loop between two builds.
    pub fn restarted(&self, previous: Snapshot, verified: Snapshot) -> Result<Self, Error> {
        let active = self.active.ok_or(Error::Stale)?;
        if self.stopped
            || self.prepared.is_some()
            || active.attempted != Some(verified.run)
            || active.current() != Some(previous)
            || previous.id != verified.id
            || (previous.run.session == verified.run.session
                && previous.run.instance >= verified.run.instance)
            || !active.fresh_process(verified.run)
        {
            return Err(Error::Stale);
        }
        let mut next = self.next()?;
        let transition = next.active.as_mut().ok_or(Error::Stale)?;
        transition.attempted = None;
        match active.stage {
            Stage::Stable => transition.change.target = verified,
            Stage::Restored(_) => transition.stage = Stage::Restored(verified.run),
            Stage::Applying
            | Stage::Observing
            | Stage::Publishing
            | Stage::Restoring(_)
            | Stage::RecoveryFailed
            | Stage::StartFailed => return Err(Error::Stale),
        }
        Ok(next)
    }

    /// The owner proved that the stable process has exited, but could not
    /// verify its replacement. Retain the images for explicit repair without
    /// treating a failed launch as another retryable process exit.
    pub fn restart_failed(&self, previous: Snapshot) -> Result<Self, Error> {
        let active = self.active.ok_or(Error::Stale)?;
        if self.stopped
            || self.prepared.is_some()
            || !matches!(active.stage, Stage::Stable | Stage::Restored(_))
            || active.current() != Some(previous)
        {
            return Err(Error::Stale);
        }
        let mut next = self.advance(active.change, active.stage, Stage::RecoveryFailed)?;
        // Exhausting the retry budget can bypass claim_restart. Once we
        // leave Restored the stage no longer carries the published run.
        // An outstanding claim, when present, already has a higher instance
        // in this session (or belongs to the new app session).
        if let Stage::Restored(run) = active.stage {
            next.active.as_mut().ok_or(Error::Stale)?.attempted = active.attempted.or(Some(run));
        }
        Ok(next)
    }

    /// A failed start, missing proof or wrong snapshot must never publish a
    /// successful rollback. The recovery run is distinct from the retired one.
    pub fn finish_restore(
        &self,
        change: Change,
        run: Run,
        verified: Option<Snapshot>,
    ) -> Result<Self, Error> {
        let active = self.active.ok_or(Error::Stale)?;
        let old = active.fallback.ok_or(Error::Stale)?;
        if !active.fresh_process(run) {
            return Err(Error::Stale);
        }
        let stage = if verified == Some(Snapshot { run, ..old }) {
            Stage::Restored(run)
        } else {
            Stage::RecoveryFailed
        };
        let mut next = self.advance(change, Stage::Restoring(run), stage)?;
        if stage == Stage::RecoveryFailed {
            next.active.as_mut().ok_or(Error::Stale)?.attempted = Some(run);
        }
        Ok(next)
    }

    /// After publishing a verified ordinary process, hand ownership back to
    /// the ordinary lifecycle. No extension replay may outlive that transfer.
    /// The caller must establish the image kind and hold the writer through
    /// publication. An interrupted or superseded transfer keeps its record.
    pub fn release_restored(&self, published: Snapshot) -> Result<Self, Error> {
        let active = self.active.ok_or(Error::Stale)?;
        if self.resume() != Resume::Normal
            || active.stage != Stage::Restored(published.run)
            || active.current() != Some(published)
            || active.attempted.is_some()
        {
            return Err(Error::Stale);
        }
        let mut next = self.next()?;
        next.active = None;
        Ok(next)
    }

    /// Retain the active references until owned resources have actually been
    /// retired. A reservation has no side effects and must not survive a stop,
    /// otherwise it prevents an explicit new start after a crash.
    pub fn stop(&self) -> Result<Self, Error> {
        let mut next = self.next()?;
        next.stopped = true;
        next.prepared = None;
        Ok(next)
    }

    /// Only an explicit new start may consume a stop after cleanup.
    pub fn start_after_stop(&self) -> Result<Self, Error> {
        if !self.stopped
            || self.prepared.is_some()
            || self.active.is_some_and(|t| t.stage == Stage::Publishing)
        {
            return Err(Error::Stale);
        }
        Ok(Self {
            revision: self.next()?.revision,
            ..Self::default()
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Health {
    Pending,
    Stable,
    Restore,
}

/// Ephemeral evidence is never replayed from disk. A wake or app restart
/// requires fresh verification and a new observation window.
pub struct Observation {
    change: Change,
    since: Instant,
    last: Instant,
    failed: bool,
    result: Health,
}

impl Observation {
    #[must_use]
    pub const fn new(change: Change, now: Instant) -> Self {
        Self {
            change,
            since: now,
            last: now,
            failed: false,
            result: Health::Pending,
        }
    }

    /// Only local probes count. Ignore out-of-order replies and never let a
    /// late success reverse two consecutive failures.
    pub fn sample(&mut self, change: Change, now: Instant, healthy: bool) -> Result<Health, Error> {
        if self.change != change || now <= self.last || self.result != Health::Pending {
            return Err(Error::Stale);
        }
        self.last = now;
        if !healthy && self.failed {
            self.result = Health::Restore;
        } else if healthy && now.duration_since(self.since) >= Duration::from_secs(10) {
            self.result = Health::Stable;
        }
        self.failed = !healthy;
        Ok(self.result)
    }
}
