//! A network event invalidates local readiness evidence even if two samples
//! have identical interface names. Never use this coalescing clock for exits.
use std::sync::LazyLock;
use tokio::sync::watch;

static REVISION: LazyLock<watch::Sender<u64>> = LazyLock::new(|| watch::channel(0).0);

pub(crate) fn invalidate() {
    REVISION.send_modify(|generation| *generation = generation.wrapping_add(1));
}

pub(crate) fn observe() -> watch::Receiver<u64> {
    REVISION.subscribe()
}

#[must_use]
pub(crate) fn revision() -> u64 {
    *REVISION.borrow()
}

/// Cancellation uses an independent cursor so the owner cannot lose the
/// event which cancelled its sample. Only wrap side-effect-free probes.
pub(crate) async fn sample<T>(
    observed: &watch::Receiver<u64>,
    probe: impl std::future::Future<Output = T>,
) -> Option<T> {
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

    #[tokio::test]
    async fn cancelling_a_sample_keeps_the_latest_event_for_the_owner() {
        let (events, mut changes) = watch::channel(0);
        let stale = async {
            events.send_replace(1);
            events.send_replace(2);
            std::future::pending::<()>().await;
        };
        assert_eq!(sample(&changes, stale).await, None);
        assert!(changes.has_changed().unwrap());
        assert_eq!(sample(&changes, async { 0 }).await, None);
        assert_eq!(*changes.borrow_and_update(), 2);
        assert_eq!(sample(&changes, async { 2 }).await, Some(2));
        assert!(!changes.has_changed().unwrap());
    }
}
