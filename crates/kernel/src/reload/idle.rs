//! One pending background intent per active run. Do not retain prepared
//! files here: they could expire before the forced reconnect deadline.
use super::{ReloadCause, ReloadUrgency};
use crate::KernelKind;
use std::time::{Duration, Instant};

const TIMEOUT: Duration = Duration::from_secs(600);
const WARNING: Duration = Duration::from_secs(30);
const QUIET: Duration = Duration::from_secs(3);
const MAX_SAMPLE_GAP: Duration = Duration::from_millis(1500);
const RATE: u64 = 8 * 1024;

/// A single fresh observation of both rates and the business connection
/// count. Pass None when any measurement is missing or unreliable.
#[derive(Clone, Copy)]
pub struct Observation {
    pub upload: u64,
    pub download: u64,
    pub connections: usize,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Refresh {
    pub operation: u64,
    pub cause: ReloadCause,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Decision {
    Stale,
    Waiting,
    Warn,
    Deferred,
    Apply(Refresh),
}

struct Pending {
    latest: Refresh,
    since: Instant,
    observed: Option<Instant>,
    quiet: Option<Instant>,
    warned: Option<Instant>,
    deferred: bool,
}

/// Create a fresh queue when the active target changes. Compare the complete
/// session, instance and apply identity before accepting any asynchronous input.
pub struct IdleQueue<R> {
    run: R,
    kind: KernelKind,
    last: Option<u64>,
    pending: Option<Pending>,
    applying: Option<Pending>,
}

impl<R: Eq> IdleQueue<R> {
    #[must_use]
    pub const fn new(run: R, kind: KernelKind) -> Self {
        Self {
            run,
            kind,
            last: None,
            pending: None,
            applying: None,
        }
    }

    /// Queue in intent order, independent of download completion order.
    #[must_use]
    pub fn submit(&mut self, run: &R, request: Refresh, now: Instant) -> Decision {
        if run != &self.run || self.last.is_some_and(|last| request.operation <= last) {
            return Decision::Stale;
        }
        self.last = Some(request.operation);
        self.applying = None;
        if self.kind == KernelKind::Mihomo || request.cause.urgency() == ReloadUrgency::Immediate {
            self.pending = None;
            return Decision::Apply(request);
        }
        let pending = self.pending.get_or_insert(Pending {
            latest: request,
            since: now,
            observed: None,
            quiet: None,
            warned: None,
            deferred: false,
        });
        pending.latest = request;
        if pending.deferred {
            Decision::Deferred
        } else {
            Decision::Waiting
        }
    }

    /// Expose the latest version and its total pending time, even while
    /// deferred. A deferred or empty queue needs no background sampler.
    #[must_use]
    pub fn pending(&self, now: Instant) -> Option<(Refresh, Duration, bool)> {
        let item = self.pending.as_ref()?;
        Some((
            item.latest,
            now.saturating_duration_since(item.since),
            item.deferred,
        ))
    }

    #[must_use]
    pub fn warned(&self) -> bool {
        self.pending
            .as_ref()
            .is_some_and(|item| item.warned.is_some())
    }

    fn current(&mut self, run: &R, operation: u64) -> Option<&mut Pending> {
        self.pending
            .as_mut()
            .filter(|item| run == &self.run && item.latest.operation == operation)
    }

    #[must_use]
    pub fn defer(&mut self, run: &R, operation: u64) -> Decision {
        let Some(item) = self.current(run, operation) else {
            return Decision::Stale;
        };
        item.deferred = true;
        item.quiet = None;
        Decision::Deferred
    }

    #[must_use]
    pub fn apply_now(&mut self, run: &R, operation: u64) -> Decision {
        let Some(item) = self.current(run, operation) else {
            return Decision::Stale;
        };
        let request = item.latest;
        self.applying = self.pending.take();
        Decision::Apply(request)
    }

    /// A failed check stays available for explicit retry. Never restore it
    /// over a replacement or automatically loop on a rejected document.
    #[must_use]
    pub fn failed(&mut self, run: &R, operation: u64) -> Decision {
        if run != &self.run || self.last != Some(operation) || self.applying.is_none() {
            return Decision::Stale;
        }
        self.pending = self.applying.take();
        self.defer(run, operation)
    }

    /// Sample once per second. Missing samples, a sleep gap or any live
    /// business flow invalidate the entire three-second quiet interval.
    #[must_use]
    pub fn observe(
        &mut self,
        run: &R,
        operation: u64,
        now: Instant,
        sample: Option<Observation>,
    ) -> Decision {
        let Some(item) = self.current(run, operation) else {
            return Decision::Stale;
        };
        if item.deferred {
            return Decision::Deferred;
        }
        if now < item.since || item.observed.is_some_and(|last| now <= last) {
            return Decision::Stale;
        }
        if item
            .observed
            .replace(now)
            .is_some_and(|last| now.duration_since(last) > MAX_SAMPLE_GAP)
        {
            item.quiet = None;
        }
        if sample.is_some_and(|v| v.upload < RATE && v.download < RATE && v.connections == 0) {
            let first = *item.quiet.get_or_insert(now);
            if now.duration_since(first) >= QUIET {
                return self.apply_now(run, operation);
            }
        } else {
            item.quiet = None;
        }
        let elapsed = now.duration_since(item.since);
        if elapsed >= TIMEOUT - WARNING && item.warned.is_none() {
            item.warned = Some(now);
            return Decision::Warn;
        }
        // A delayed wake must still offer a real opportunity to defer.
        if elapsed >= TIMEOUT
            && item
                .warned
                .is_some_and(|at| now.saturating_duration_since(at) >= WARNING)
        {
            return self.apply_now(run, operation);
        }
        Decision::Waiting
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const LOW: Observation = Observation {
        upload: RATE - 1,
        download: RATE - 1,
        connections: 0,
    };
    const FIRST: Refresh = Refresh {
        operation: 1,
        cause: ReloadCause::SubscriptionUpdate,
    };
    const NEXT: Refresh = Refresh {
        operation: 2,
        cause: ReloadCause::RuleSetRefresh,
    };

    #[test]
    fn both_rates_and_connections_are_required_for_the_full_window() {
        let start = Instant::now();
        let at = |secs| start + Duration::from_secs(secs);
        for interruption in [
            None,
            Some(Observation {
                upload: RATE,
                ..LOW
            }),
            Some(Observation {
                download: RATE,
                ..LOW
            }),
            Some(Observation {
                connections: 1,
                ..LOW
            }),
        ] {
            let mut queue = IdleQueue::new(7, KernelKind::SingBox);
            assert_eq!(queue.submit(&7, FIRST, start), Decision::Waiting);
            for i in [0, 1, 2] {
                assert_eq!(queue.observe(&7, 1, at(i), Some(LOW)), Decision::Waiting);
            }
            assert_eq!(queue.observe(&7, 1, at(3), interruption), Decision::Waiting);
            assert_eq!(queue.observe(&7, 1, at(2), Some(LOW)), Decision::Stale);
            for i in [4, 5, 6, 10, 11, 12] {
                assert_eq!(queue.observe(&7, 1, at(i), Some(LOW)), Decision::Waiting);
            }
            assert_eq!(
                queue.observe(&7, 1, at(13), Some(LOW)),
                Decision::Apply(FIRST)
            );
            assert_eq!(queue.observe(&7, 1, at(14), Some(LOW)), Decision::Stale);
        }
    }

    #[test]
    fn replacing_an_intent_does_not_reset_the_deadline_or_reenable_old_callbacks() {
        let now = Instant::now();
        let mut queue = IdleQueue::new(7, KernelKind::SingBox);
        assert_eq!(queue.submit(&7, FIRST, now), Decision::Waiting);
        assert_eq!(
            queue.observe(&7, 1, now + TIMEOUT - WARNING, None),
            Decision::Warn
        );
        assert_eq!(queue.submit(&7, NEXT, now + TIMEOUT), Decision::Waiting);
        assert_eq!(queue.submit(&7, FIRST, now + TIMEOUT), Decision::Stale);
        assert_eq!(queue.defer(&7, 1), Decision::Stale);
        assert_eq!(queue.apply_now(&8, 2), Decision::Stale);
        assert_eq!(queue.observe(&7, 1, now + TIMEOUT, None), Decision::Stale);
        assert_eq!(
            queue.observe(&7, 2, now + TIMEOUT, None),
            Decision::Apply(NEXT)
        );
        assert_eq!(queue.pending(now), None);
    }

    #[test]
    fn failed_application_keeps_age_but_cannot_replace_a_newer_intent() {
        let now = Instant::now();
        let mut queue = IdleQueue::new(7, KernelKind::SingBox);
        assert_eq!(queue.submit(&7, FIRST, now), Decision::Waiting);
        assert_eq!(queue.apply_now(&7, 1), Decision::Apply(FIRST));
        assert_eq!(queue.failed(&8, 1), Decision::Stale);
        assert_eq!(queue.failed(&7, 1), Decision::Deferred);
        assert_eq!(queue.pending(now + TIMEOUT), Some((FIRST, TIMEOUT, true)));
        assert_eq!(queue.apply_now(&7, 1), Decision::Apply(FIRST));
        assert_eq!(queue.submit(&7, NEXT, now), Decision::Waiting);
        assert_eq!(queue.failed(&7, 1), Decision::Stale);
        assert_eq!(queue.pending(now), Some((NEXT, Duration::ZERO, false)));
    }

    #[test]
    fn session_deferral_survives_refresh_until_explicit_apply_or_immediate_change() {
        let now = Instant::now();
        let mut queue = IdleQueue::new(7, KernelKind::Mihomo);
        assert_eq!(queue.submit(&7, FIRST, now), Decision::Apply(FIRST));
        for manual in [true, false] {
            let mut active = IdleQueue::new(7, KernelKind::SingBox);
            assert_eq!(active.submit(&7, FIRST, now), Decision::Waiting);
            assert_eq!(active.observe(&7, 1, now + TIMEOUT, None), Decision::Warn);
            assert_eq!(active.defer(&7, 1), Decision::Deferred);
            assert_eq!(active.submit(&7, NEXT, now + TIMEOUT), Decision::Deferred);
            assert_eq!(
                active.observe(&7, 2, now + TIMEOUT * 2, Some(LOW)),
                Decision::Deferred
            );
            assert_eq!(
                active.pending(now + TIMEOUT * 2),
                Some((NEXT, TIMEOUT * 2, true))
            );
            if manual {
                assert_eq!(active.apply_now(&7, 2), Decision::Apply(NEXT));
            } else {
                let immediate = Refresh {
                    operation: 3,
                    cause: ReloadCause::ConfigSave,
                };
                assert_eq!(
                    active.submit(&7, immediate, now + TIMEOUT * 2),
                    Decision::Apply(immediate)
                );
            }
            assert_eq!(active.pending(now), None);
        }
    }
}
