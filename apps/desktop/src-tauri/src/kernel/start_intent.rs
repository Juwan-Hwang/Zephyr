//! Ordinary startup has one active intent. A newer request can invalidate
//! preparation, but only a holder of the lifecycle lock may replace the intent.
use std::sync::{Arc, Mutex, Weak};
use tokio::sync::{Semaphore, SemaphorePermit};

pub(crate) static STARTS: Starts = Starts::new();

pub(crate) struct Starts {
    current: Mutex<Weak<()>>,
    check: Semaphore,
}

pub(crate) struct Intent<'a> {
    starts: &'a Starts,
    owner: Arc<()>,
}

impl Starts {
    const fn new() -> Self {
        Self {
            current: Mutex::new(Weak::new()),
            check: Semaphore::const_new(1),
        }
    }

    /// Wake recovery yields to an in-flight user request, including one that
    /// is waiting to re-enter admission after a successful check.
    pub(crate) fn begin(&self, background: bool) -> Option<Intent<'_>> {
        let mut current = self.current.lock().ok()?;
        if background && current.strong_count() != 0 {
            return None;
        }
        let owner = Arc::new(());
        *current = Arc::downgrade(&owner);
        drop(current);
        Some(Intent {
            starts: self,
            owner,
        })
    }

    pub(crate) fn active(&self, id: &Weak<()>) -> bool {
        id.strong_count() != 0 && self.current.lock().is_ok_and(|current| current.ptr_eq(id))
    }
}

impl<'a> Intent<'a> {
    pub(crate) fn id(&self) -> Weak<()> {
        Arc::downgrade(&self.owner)
    }

    pub(crate) fn current(&self) -> bool {
        self.starts.active(&self.id())
    }

    /// Move the permit into the blocking task. Aborting the awaiting future
    /// does not release the slot until its child is actually reaped.
    pub(crate) async fn permit(&self) -> Option<SemaphorePermit<'a>> {
        let permit = self.starts.check.acquire().await.ok()?;
        self.current().then_some(permit)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn only_the_newest_request_can_admit_and_wake_cannot_preempt_it() {
        let starts = Starts::new();
        let a = starts.begin(true).unwrap();
        let worker = a.permit().await.unwrap();
        let b = starts.begin(false).unwrap();
        assert!(!a.current());
        assert!(starts.begin(true).is_none());
        let mut queued = Box::pin(b.permit());
        assert!(futures_util::poll!(&mut queued).is_pending());
        let c = starts.begin(false).unwrap();
        drop(worker);
        assert!(queued.await.is_none());
        assert!(!b.current());
        assert!(c.current());
        let active = c.permit().await.unwrap();
        let id = c.id();
        drop(c);
        assert!(!starts.active(&id));
        let wake = starts.begin(true).unwrap();
        let mut waiting = Box::pin(wake.permit());
        assert!(futures_util::poll!(&mut waiting).is_pending());
        drop(active);
        assert!(waiting.await.is_some());
    }
}
