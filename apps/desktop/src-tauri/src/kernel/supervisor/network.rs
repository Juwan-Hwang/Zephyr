//! A network event invalidates local readiness evidence even if two samples
//! have identical interface names. Never use this coalescing clock for exits.
use std::sync::LazyLock;
use tokio::sync::watch;

static REVISION: LazyLock<watch::Sender<u64>> = LazyLock::new(|| watch::channel(0).0);

pub(crate) fn invalidate() {
    REVISION.send_modify(|generation| *generation = generation.wrapping_add(1));
}

pub(super) fn observe() -> watch::Receiver<u64> {
    REVISION.subscribe()
}

#[must_use]
pub(crate) fn revision() -> u64 {
    *REVISION.borrow()
}
