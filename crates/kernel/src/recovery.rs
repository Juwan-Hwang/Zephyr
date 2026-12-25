//! Durable handoff state. Snapshot IDs are random references into a separate
//! private store. No paths, profile text or control credentials belong here.
//! Persist each returned state before performing the corresponding side effect.
use serde::{Deserialize, Serialize};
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
}

impl Transition {
    fn current(&self) -> Option<Snapshot> {
        match self.stage {
            Stage::Observing | Stage::Stable => Some(self.change.target),
            Stage::Restored(run) => Some(Snapshot {
                run,
                ..self.fallback?
            }),
            Stage::Applying | Stage::Restoring(_) | Stage::RecoveryFailed | Stage::StartFailed => {
                None
            }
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
    change: Change,
    base: Option<Snapshot>,
}

/// Preparing C must not destroy B's observation or A's recovery material.
/// On restart discard only the reservation, then reconcile the prior stage.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Journal {
    revision: u64,
    stopped: bool,
    prepared: Option<Reservation>,
    active: Option<Transition>,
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
            Some(t) => match t.stage {
                Stage::Applying => Resume::RollBack,
                Stage::Observing => Resume::VerifyTarget,
                Stage::Restoring(run) => Resume::VerifyRestore(run),
                Stage::Stable | Stage::Restored(_) => Resume::Normal,
                Stage::RecoveryFailed | Stage::StartFailed => Resume::Repair,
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
        if let Some(active) = self.active {
            let current = active.current().ok_or(Error::Frozen)?;
            if base != Some(current) || active.change == change {
                return Err(Error::Stale);
            }
        }
        if base.is_some_and(|b| b.run == change.target.run || b.id == change.target.id) {
            return Err(Error::Stale);
        }
        let mut next = self.next()?;
        next.prepared = Some(Reservation { change, base });
        Ok(next)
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
        if self.stopped || self.prepared != Some(Reservation { change, base }) {
            return Err(Error::Stale);
        }
        let mut next = self.cancel(change)?;
        let fallback = if let Some(active) = self.active {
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

    /// Claim the sole recovery attempt. A stable crash loop can use the
    /// previous snapshot only after the host rechecks intent and protection.
    pub fn restore(&self, change: Change, run: Run, crash_loop: bool) -> Result<Self, Error> {
        let active = self.active.ok_or(Error::Stale)?;
        let allowed = if crash_loop {
            active.stage == Stage::Stable
        } else {
            matches!(active.stage, Stage::Applying | Stage::Observing)
        };
        if !allowed || run == change.target.run || active.fallback.is_some_and(|b| b.run == run) {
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

    /// A failed start, missing proof or wrong snapshot must never publish a
    /// successful rollback. The recovery run is distinct from the retired one.
    pub fn finish_restore(
        &self,
        change: Change,
        run: Run,
        verified: Option<Snapshot>,
    ) -> Result<Self, Error> {
        let old = self.active.and_then(|t| t.fallback).ok_or(Error::Stale)?;
        let stage = if verified == Some(Snapshot { run, ..old }) {
            Stage::Restored(run)
        } else {
            Stage::RecoveryFailed
        };
        self.advance(change, Stage::Restoring(run), stage)
    }

    /// Retain the references until owned resources have actually been retired.
    pub fn stop(&self) -> Result<Self, Error> {
        let mut next = self.next()?;
        next.stopped = true;
        Ok(next)
    }

    /// Only an explicit new start may consume a stop after cleanup.
    pub fn start_after_stop(&self) -> Result<Self, Error> {
        if !self.stopped {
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
