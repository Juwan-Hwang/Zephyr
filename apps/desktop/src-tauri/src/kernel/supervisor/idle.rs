//! One refresh queue per confirmed process generation. The caller schedules
//! ticks only while pending. No timer, traffic query or task on the fast path.
use super::{ManagedChild, PrimaryPeer, ProcessRole, RunRef};
use serde::{de::IgnoredAny, Deserialize};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use zephyr_kernel::{
    managed::AuditedConfig,
    reload::idle::{Decision, IdleQueue, Observation, Refresh, RestartIntent},
    ClashRequest, KernelKind,
};

// Controller counters are cumulative bytes, not rates. Do not materialize
// destination names, process paths, addresses or per-connection statistics.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Totals {
    upload_total: u64,
    download_total: u64,
    connections: Vec<IgnoredAny>,
}

impl Totals {
    fn since(&self, previous: &Self, elapsed: Duration) -> Option<Observation> {
        let rate = |total: u64, old| {
            u64::try_from(
                (u128::from(total.checked_sub(old)?) * 1_000_000_000)
                    .checked_div(elapsed.as_nanos())?,
            )
            .ok()
        };
        Some(Observation {
            upload: rate(self.upload_total, previous.upload_total)?,
            download: rate(self.download_total, previous.download_total)?,
            connections: self.connections.len(),
        })
    }
}

pub(super) struct RefreshState {
    queue: IdleQueue<RunRef>,
    last: Option<(Instant, Totals)>,
    ticket: u64,
}

impl RefreshState {
    const fn new(run: RunRef, kind: KernelKind) -> Self {
        Self {
            queue: IdleQueue::new(run, kind),
            last: None,
            ticket: 0,
        }
    }

    fn observe(
        &mut self,
        run: RunRef,
        operation: u64,
        now: Instant,
        totals: Option<Totals>,
    ) -> Decision {
        let sample = totals.as_ref().and_then(|value| {
            let (at, previous) = self.last.as_ref()?;
            value.since(previous, now.checked_duration_since(*at)?)
        });
        self.last = totals.map(|value| (now, value));
        self.queue.observe(&run, operation, now, sample)
    }
}

/// A weak reference cannot keep the child, its cache lease or its secret alive.
pub struct RefreshHandle(PrimaryPeer);

impl ManagedChild {
    #[must_use]
    pub fn refresh_handle(&self, run: RunRef) -> RefreshHandle {
        RefreshHandle(self.primary_peer(run))
    }

    pub(crate) fn interrupted_refresh(&self, run: RunRef) -> Option<RestartIntent> {
        let mut process = self.0.lock().ok()?;
        if process.requested || process.delivery.frozen() || process.try_wait().ok()?.is_none() {
            return None;
        }
        process
            .delivery
            .refresh
            .as_ref()?
            .queue
            .restart_intent(&run)
    }
}

impl RefreshHandle {
    fn with<T>(
        &self,
        f: impl FnOnce(&mut RefreshState, Option<&Arc<AuditedConfig>>) -> T,
    ) -> Option<T> {
        let handle = self.0.process.upgrade()?;
        // A busy monitor must not lose the only sampler or the intent.
        let mut process = handle.lock().ok()?;
        let registration = process.registration.as_ref()?;
        let kind = registration.kind;
        if registration.owner.role != ProcessRole::Primary
            || registration.owner.run != self.0.run
            || !matches!(kind, KernelKind::SingBox | KernelKind::Xray)
            || process.requested
            || process.delivery.frozen()
            || !matches!(process.try_wait(), Ok(None))
        {
            return None;
        }
        let delivery = &mut process.delivery;
        let config = delivery.confirmed.as_ref();
        if kind == KernelKind::SingBox && config.is_none() {
            return None;
        }
        let state = delivery
            .refresh
            .get_or_insert_with(|| RefreshState::new(self.0.run, kind));
        let outcome = f(state, config);
        drop(process);
        Some(outcome)
    }

    #[must_use]
    pub fn submit(&self, refresh: Refresh) -> Option<Decision> {
        self.with(|state, _| state.queue.submit(&self.0.run, refresh, Instant::now()))
    }

    pub(crate) fn restore(&self, intent: RestartIntent) -> Option<(u64, Decision)> {
        self.with(|state, _| state.queue.restore(&self.0.run, intent))?
    }

    pub(crate) fn has_intent(&self) -> bool {
        self.with(|state, _| state.queue.restart_intent(&self.0.run).is_some()) == Some(true)
    }

    #[must_use]
    pub fn pending(&self) -> Option<(Refresh, Duration, bool)> {
        self.with(|state, _| state.queue.pending(Instant::now()))?
    }

    pub(crate) fn status(&self) -> Option<(Refresh, Duration, bool, bool)> {
        self.with(|state, _| {
            let (request, elapsed, deferred) = state.queue.pending(Instant::now())?;
            Some((request, elapsed, deferred, state.queue.warned()))
        })?
    }

    #[must_use]
    pub fn defer(&self, operation: u64) -> Option<Decision> {
        self.with(|state, _| state.queue.defer(&self.0.run, operation))
    }

    #[must_use]
    pub fn apply_now(&self, operation: u64) -> Option<Decision> {
        self.with(|state, _| state.queue.apply_now(&self.0.run, operation))
    }

    pub(crate) fn failed(&self, operation: u64) -> Option<Decision> {
        self.with(|state, _| state.queue.failed(&self.0.run, operation))
    }

    /// A superseded tick cannot consume a later refresh. The same check is
    /// made before credentials are sent and again after reading the reply.
    #[cfg(test)]
    pub async fn tick(&self) -> Option<Decision> {
        self.tick_for(self.pending()?.0.operation).await
    }

    pub(crate) async fn tick_for(&self, operation: u64) -> Option<Decision> {
        let (request, ticket, config) = self.with(|state, config| {
            let (request, _, false) = state.queue.pending(Instant::now())? else {
                return None;
            };
            if request.operation != operation {
                return None;
            }
            state.ticket = state.ticket.checked_add(1)?;
            Some((request, state.ticket, config.cloned()))
        })??;
        let active = |state: &RefreshState| {
            state.ticket == ticket
                && state
                    .queue
                    .pending(Instant::now())
                    .is_some_and(|(latest, _, deferred)| !deferred && latest == request)
        };
        // A routed process has no authenticated Clash counters. Missing data
        // can advance the warning/deadline, never the quiet window.
        let Some(host) = config.as_ref().and_then(|audit| audit.host()) else {
            return self.with(|state, _| {
                if !active(state) {
                    return Decision::Stale;
                }
                state.observe(self.0.run, request.operation, Instant::now(), None)
            });
        };
        let body = crate::kernel::control::ready::read_primary(
            &self.0,
            host.controller_port,
            host.secret,
            &ClashRequest::connections(),
            256 * 1024,
            tokio::time::Instant::now() + Duration::from_millis(900),
            || self.with(|state, _| active(state)) == Some(true),
        )
        .await;
        let totals = body.and_then(|bytes| serde_json::from_slice(&bytes).ok());
        self.with(|state, _| {
            if !active(state) {
                return Decision::Stale;
            }
            state.observe(self.0.run, request.operation, Instant::now(), totals)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counters_require_a_complete_monotonic_pair() -> Result<(), Box<dyn std::error::Error>> {
        for body in [
            r#"{"uploadTotal":1,"connections":[]}"#,
            r#"{"uploadTotal":1,"downloadTotal":1,"connections":null}"#,
            r#"{"uploadTotal":1,"downloadTotal":1,"connections":[],"connections":[]}"#,
        ] {
            assert!(serde_json::from_str::<Totals>(body).is_err());
        }
        let previous: Totals =
            serde_json::from_str(r#"{"uploadTotal":1,"downloadTotal":4,"connections":[]}"#)?;
        let current: Totals = serde_json::from_str(
            r#"{"uploadTotal":4097,"downloadTotal":6,"connections":[{"host":"private"}]}"#,
        )?;
        let elapsed = Duration::from_millis(500);
        let sample = current.since(&previous, elapsed).ok_or("missing rate")?;
        assert_eq!(
            (sample.upload, sample.download, sample.connections),
            (8192, 4, 1)
        );
        assert!(previous.since(&current, elapsed).is_none());
        assert!(current.since(&previous, Duration::ZERO).is_none());
        Ok(())
    }
}
