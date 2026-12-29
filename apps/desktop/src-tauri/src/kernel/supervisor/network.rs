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
    fn advance(&mut self) {
        self.revision = self.revision.wrapping_add(1);
    }

    #[cfg(any(test, target_os = "linux", target_os = "windows", target_os = "macos"))]
    fn power(&mut self, sleeping: bool) {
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
    let state = NETWORK.borrow();
    !state.sleeping && state.revision == revision
}

pub(crate) fn invalidate() {
    NETWORK.send_modify(Network::advance);
}

pub(crate) fn observe() -> watch::Receiver<Network> {
    NETWORK.subscribe()
}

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
