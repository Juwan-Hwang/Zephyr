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

/// Session intent only. Traffic observations belong to the exited process.
pub struct RestartIntent {
    kind: KernelKind,
    latest: Refresh,
    since: Instant,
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

    /// Capture before retiring an unexpectedly exited run. An interrupted
    /// application must be retried explicitly, not started a second time.
    #[must_use]
    pub fn restart_intent(&self, run: &R) -> Option<RestartIntent> {
        if run != &self.run {
            return None;
        }
        let item = self.pending.as_ref().or(self.applying.as_ref())?;
        Some(RestartIntent {
            kind: self.kind,
            latest: item.latest,
            since: item.since,
            warned: item.warned,
            deferred: item.deferred || self.applying.is_some(),
        })
    }

    /// Only a fresh queue for the same authorized target may inherit intent.
    #[must_use]
    pub fn restore(&mut self, run: &R, intent: RestartIntent) -> Option<(u64, Decision)> {
        if run != &self.run || self.kind != intent.kind || self.last.is_some() {
            return None;
        }
        let operation = intent.latest.operation;
        self.last = Some(operation);
        self.pending = Some(Pending {
            latest: intent.latest,
            since: intent.since,
            observed: None,
            quiet: None,
            warned: intent.warned,
            deferred: intent.deferred,
        });
        Some((
            operation,
            if intent.deferred {
                Decision::Deferred
            } else {
                Decision::Waiting
            },
        ))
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
    fn restart_keeps_the_original_deadline_but_requires_fresh_samples() -> Result<(), &'static str>
    {
        let now = Instant::now();
        let mut old = IdleQueue::new(7, KernelKind::SingBox);
        assert_eq!(old.submit(&7, FIRST, now), Decision::Waiting);
        assert!(old.restart_intent(&8).is_none());
        for i in 0..3 {
            assert_eq!(
                old.observe(&7, 1, now + Duration::from_secs(i), Some(LOW)),
                Decision::Waiting
            );
        }
        let mut new = IdleQueue::new(8, KernelKind::SingBox);
        assert_eq!(
            new.restore(&8, old.restart_intent(&7).ok_or("missing intent")?),
            Some((1, Decision::Waiting))
        );
        let next = now + QUIET;
        assert_eq!(new.observe(&7, 1, next, Some(LOW)), Decision::Stale);
        assert_eq!(new.observe(&8, 1, next, Some(LOW)), Decision::Waiting);
        assert_eq!(
            new.observe(&8, 1, now + TIMEOUT - WARNING, None),
            Decision::Warn
        );
        let mut again = IdleQueue::new(9, KernelKind::SingBox);
        assert_eq!(
            again.restore(&9, new.restart_intent(&8).ok_or("missing warning")?),
            Some((1, Decision::Waiting))
        );
        assert!(again.warned());
        assert_eq!(
            again.observe(&9, 1, now + TIMEOUT, None),
            Decision::Apply(FIRST)
        );
        Ok(())
    }

    #[test]
    fn restart_retains_deferral_and_never_overwrites_a_new_intent() -> Result<(), &'static str> {
        let now = Instant::now();
        for interrupted in [false, true] {
            let mut old = IdleQueue::new(7, KernelKind::Xray);
            assert_eq!(old.submit(&7, FIRST, now), Decision::Waiting);
            if interrupted {
                assert_eq!(old.apply_now(&7, 1), Decision::Apply(FIRST));
            } else {
                assert_eq!(old.defer(&7, 1), Decision::Deferred);
            }
            let intent = || old.restart_intent(&7).ok_or("missing deferral");
            assert!(IdleQueue::new(8, KernelKind::SingBox)
                .restore(&8, intent()?)
                .is_none());
            let mut new = IdleQueue::new(8, KernelKind::Xray);
            assert!(new.restore(&7, intent()?).is_none());
            assert_eq!(new.restore(&8, intent()?), Some((1, Decision::Deferred)));
            assert_eq!(new.apply_now(&7, 1), Decision::Stale);
            assert_eq!(new.submit(&8, NEXT, now + TIMEOUT), Decision::Deferred);
            assert!(new.restore(&8, intent()?).is_none());
            assert_eq!(new.pending(now + TIMEOUT), Some((NEXT, TIMEOUT, true)));
            assert_eq!(new.apply_now(&8, 2), Decision::Apply(NEXT));
        }
        Ok(())
    }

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
