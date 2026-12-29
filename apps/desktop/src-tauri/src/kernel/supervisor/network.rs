//! A network event invalidates local readiness evidence even if two samples
//! have identical interface names. Never use this coalescing clock for exits.
use std::sync::LazyLock;
use tokio::sync::watch;

#[derive(Clone, Copy, Default)]
pub(crate) struct Network {
    pub revision: u64,
    pub sleeping: bool,
    pub wake: u64,
}

static NETWORK: LazyLock<watch::Sender<Network>> =
    LazyLock::new(|| watch::channel(Network::default()).0);

impl Network {
    fn awake_revision(self) -> Option<u64> {
        (!self.sleeping).then_some(self.revision)
    }

    const fn advance(&mut self) {
        self.revision = self.revision.wrapping_add(1);
    }

    #[cfg(any(test, target_os = "linux", target_os = "windows", target_os = "macos"))]
    const fn power(&mut self, sleeping: bool) {
        self.sleeping = sleeping;
        self.advance();
        if !sleeping {
            self.wake = self.revision;
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos"))]
pub(crate) fn power(sleeping: bool) {
    NETWORK.send_modify(|state| state.power(sleeping));
}

#[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos"))]
pub(crate) fn sleeping() -> bool {
    NETWORK.borrow().sleeping
}

pub(crate) fn awake_at(revision: u64) -> bool {
    awake_revision() == Some(revision)
}

/// A stable revision during suspend is not evidence for a new plan.
pub(crate) fn awake_revision() -> Option<u64> {
    NETWORK.borrow().awake_revision()
}

pub(crate) fn invalidate() {
    NETWORK.send_modify(Network::advance);
}

pub(crate) fn observe() -> watch::Receiver<Network> {
    NETWORK.subscribe()
}

/// Wait without a lifecycle guard or a journal lease. The caller retains the
/// exit, not the watch channel, and must still recheck ownership on wake.
pub(crate) async fn wait_until_awake(changes: &mut watch::Receiver<Network>) -> Option<u64> {
    changes
        .wait_for(|state| !state.sleeping)
        .await
        .ok()
        .map(|state| state.revision)
}

#[cfg(test)]
#[must_use]
pub(crate) fn revision() -> u64 {
    NETWORK.borrow().revision
}

/// Cancellation uses an independent cursor so the owner cannot lose the
/// event which cancelled its sample. Only wrap side-effect-free probes.
pub(crate) async fn sample<T>(
    observed: &watch::Receiver<Network>,
    probe: impl std::future::Future<Output = T>,
) -> Option<T> {
    if observed.borrow().sleeping {
        return None;
    }
    let mut cancel = observed.clone();
    tokio::select! {
        biased;
        _ = cancel.changed() => None,
        value = probe => Some(value),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plans_cannot_capture_a_sleeping_revision_even_after_a_route_change() {
        let mut state = Network::default();
        assert_eq!(state.awake_revision(), Some(0));
        state.power(true);
        assert_eq!(state.awake_revision(), None);
        state.advance();
        assert_eq!(state.awake_revision(), None);
        state.power(false);
        assert_eq!(state.awake_revision(), Some(3));
    }

    #[test]
    fn coalescing_across_two_sleep_cycles_preserves_only_the_latest_wake() {
        let (events, mut changes) = watch::channel(Network::default());
        for _ in 0..2 {
            events.send_modify(|state| state.power(true));
            events.send_modify(Network::advance);
            events.send_modify(|state| state.power(false));
            events.send_modify(Network::advance);
        }
        let latest = *changes.borrow_and_update();
        assert!(!latest.sleeping);
        assert_eq!((latest.wake, latest.revision), (7, 8));
        assert!(!changes.has_changed().unwrap());
    }

    #[tokio::test]
    async fn deferred_exit_waits_for_power_not_routes_and_does_not_miss_an_early_wake() {
        let (events, mut changes) = watch::channel(Network::default());
        events.send_modify(|state| state.power(true));
        {
            let ready = wait_until_awake(&mut changes);
            tokio::pin!(ready);
            for _ in 0..3 {
                tokio::select! {
                    biased;
                    _ = &mut ready => panic!("recovery attempted during suspend"),
                    () = std::future::ready(()) => events.send_modify(Network::advance),
                }
            }
            events.send_modify(|state| state.power(false));
            assert_eq!(ready.await, Some(5));
        }
        events.send_modify(|state| state.power(true));
        events.send_modify(|state| state.power(false));
        events.send_modify(Network::advance);
        assert_eq!(wait_until_awake(&mut changes).await, Some(8));
        events.send_modify(|state| state.power(true));
        drop(events);
        assert_eq!(wait_until_awake(&mut changes).await, None);
    }

    #[tokio::test]
    async fn cancelling_a_sample_keeps_the_latest_event_for_the_owner() {
        let (events, mut changes) = watch::channel(Network::default());
        let stale = async {
            events.send_modify(Network::advance);
            events.send_modify(Network::advance);
            std::future::pending::<()>().await;
        };
        assert_eq!(sample(&changes, stale).await, None);
        assert!(changes.has_changed().unwrap());
        assert_eq!(sample(&changes, async { 0 }).await, None);
        assert_eq!(changes.borrow_and_update().revision, 2);
        assert_eq!(sample(&changes, async { 2 }).await, Some(2));
        assert!(!changes.has_changed().unwrap());
    }

    #[tokio::test]
    async fn suspend_cancels_inflight_probe_and_network_events_cannot_resume_it() {
        let (events, mut changes) = watch::channel(Network::default());
        let stale = async {
            events.send_modify(|state| state.power(true));
            std::future::pending::<()>().await;
        };
        assert_eq!(sample(&changes, stale).await, None);
        events.send_modify(Network::advance);
        assert!(changes.borrow_and_update().sleeping);
        assert_eq!(
            sample(&changes, async { panic!("probe during sleep") }).await,
            None::<()>
        );
        events.send_modify(|state| state.power(false));
        events.send_modify(Network::advance);
        let observed = *changes.borrow_and_update();
        assert_eq!((observed.wake, observed.revision), (3, 4));
        assert_eq!(sample(&changes, async { true }).await, Some(true));
    }
}
