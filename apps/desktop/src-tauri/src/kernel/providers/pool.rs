//! The map holds only weak subscriptions. Dropping a waiter cannot cancel
//! another waiter, and dropping the last one drops the HTTP future immediately.
use futures_util::{
    future::{BoxFuture, Shared, WeakShared},
    FutureExt as _,
};
use std::{
    collections::BTreeMap,
    future::Future,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    sync::{OwnedSemaphorePermit, Semaphore},
    time::Instant,
};

pub(super) const PARALLEL: usize = 4;
const CAPACITY: usize = 128 * 1024 * 1024;
const MAX_ENTRIES: usize = 768;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Failure {
    Policy,
    Invalid,
    Offline,
    Busy,
    Limit,
    File,
    Cancelled,
    StaleRun,
}

#[derive(Clone)]
pub(super) struct Sample {
    pub bytes: Arc<[u8]>,
    pub fetched: Instant,
    sequence: u64,
}

pub(super) struct Loaded {
    pub sample: Sample,
    /// The exact pinned bytes must be confirmed before a stale plan can run.
    pub stale: bool,
}

type Transfer = BoxFuture<'static, Result<Sample, Failure>>;
pub(super) type Flight = (u64, Option<u64>);
struct Index<K> {
    pending: BTreeMap<(Flight, K), WeakShared<Transfer>>,
    checked: BTreeMap<K, Sample>,
    sequence: u64,
    size: usize,
}

pub(super) struct Pool<K> {
    index: Mutex<Index<K>>,
    slots: Arc<Semaphore>,
}

impl<K> Default for Pool<K> {
    fn default() -> Self {
        Self {
            index: Mutex::new(Index {
                pending: BTreeMap::new(),
                checked: BTreeMap::new(),
                sequence: 0,
                size: 0,
            }),
            slots: Arc::new(Semaphore::new(PARALLEL)),
        }
    }
}

impl<K: Ord + Clone + Send + Sync> Pool<K> {
    fn join<F, Fut>(&self, key: &K, flight: Flight, fetch: F) -> Result<Shared<Transfer>, Failure>
    where
        F: FnOnce(OwnedSemaphorePermit) -> Fut + Send + 'static,
        Fut: Future<Output = Result<Vec<u8>, Failure>> + Send,
    {
        let mut index = self.index.lock().map_err(|_e| Failure::Busy)?;
        let pending_key = (flight, key.clone());
        if let Some(existing) = index
            .pending
            .get(&pending_key)
            .and_then(WeakShared::upgrade)
        {
            return Ok(existing);
        }
        if index.pending.len() >= MAX_ENTRIES {
            index.pending.retain(|_, weak| weak.upgrade().is_some());
            if index.pending.len() >= MAX_ENTRIES {
                return Err(Failure::Busy);
            }
        }
        index.sequence = index.sequence.checked_add(1).ok_or(Failure::Limit)?;
        let sequence = index.sequence;
        let slots = Arc::clone(&self.slots);
        let future = async move {
            let bytes = fetch(slots.acquire_owned().await.map_err(|_e| Failure::Busy)?).await?;
            if bytes.is_empty() {
                return Err(Failure::Invalid);
            }
            Ok(Sample {
                bytes: bytes.into(),
                fetched: Instant::now(),
                sequence,
            })
        }
        .boxed()
        .shared();
        index
            .pending
            .insert(pending_key, future.downgrade().ok_or(Failure::Busy)?);
        drop(index);
        Ok(future)
    }

    /// No interval means a file. A changed file or revoked access must be
    /// observed on every new preparation, even if its old contents were valid.
    pub async fn load<F, Fut>(
        &self,
        key: &K,
        flight: Flight,
        interval: Option<Duration>,
        fetch: F,
    ) -> Result<Loaded, Failure>
    where
        F: FnOnce(OwnedSemaphorePermit) -> Fut + Send + 'static,
        Fut: Future<Output = Result<Vec<u8>, Failure>> + Send,
    {
        let previous = self
            .index
            .lock()
            .map_err(|_e| Failure::Busy)?
            .checked
            .get(key)
            .cloned();
        if let (Some(duration), Some(sample)) = (interval, previous.as_ref()) {
            if sample.fetched.elapsed() < duration {
                return Ok(Loaded {
                    sample: sample.clone(),
                    stale: false,
                });
            }
        }
        match self.join(key, flight, fetch)?.await {
            Ok(sample) => Ok(Loaded {
                sample,
                stale: false,
            }),
            Err(Failure::Offline) if interval.is_some() => Ok(Loaded {
                sample: previous.ok_or(Failure::Offline)?,
                stale: true,
            }),
            Err(error) => Err(error),
        }
    }

    /// Promote only after the complete target self-check. Late checks cannot
    /// replace newer bytes. Eviction never invalidates a plan's owning Arc.
    pub fn remember(&self, key: &K, sample: &Sample) {
        let Ok(mut index) = self.index.lock() else {
            return;
        };
        if sample.bytes.len() > CAPACITY
            || index
                .checked
                .get(key)
                .is_some_and(|old| old.sequence >= sample.sequence)
        {
            return;
        }
        if let Some(old) = index.checked.remove(key) {
            index.size -= old.bytes.len();
        }
        while index.checked.len() >= MAX_ENTRIES || index.size + sample.bytes.len() > CAPACITY {
            let oldest = index
                .checked
                .iter()
                .min_by_key(|(_, item)| item.sequence)
                .map(|(k, _)| k.clone());
            let Some(old) = oldest.and_then(|k| index.checked.remove(&k)) else {
                return;
            };
            index.size -= old.bytes.len();
        }
        index.size += sample.bytes.len();
        index.checked.insert(key.clone(), sample.clone());
        drop(index);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::task::Poll;

    #[tokio::test]
    async fn first_waiter_can_leave_and_last_waiter_cancels() -> Result<(), Failure> {
        let pool = Pool::default();
        let (send, receive) = tokio::sync::oneshot::channel();
        let mut first = Box::pin(pool.load(&1, (1, None), None, move |_permit| async move {
            receive.await.map_err(|_e| Failure::Cancelled)
        }));
        assert!(matches!(futures_util::poll!(&mut first), Poll::Pending));
        let mut second = Box::pin(pool.load(&1, (1, None), None, |_permit| async {
            Err(Failure::Invalid)
        }));
        assert!(matches!(futures_util::poll!(&mut second), Poll::Pending));
        let newer = pool
            .load(&1, (2, None), None, |_permit| async { Ok(vec![9]) })
            .await?;
        assert_eq!(&*newer.sample.bytes, &[9]);
        drop(first);
        send.send(vec![7]).map_err(|_e| Failure::Cancelled)?;
        assert_eq!(&*second.await?.sample.bytes, &[7]);
        let (sender, receiver) = tokio::sync::oneshot::channel();
        let mut last = Box::pin(pool.load(&2, (1, None), None, move |_permit| async move {
            receiver.await.map_err(|_e| Failure::Cancelled)
        }));
        assert!(matches!(futures_util::poll!(&mut last), Poll::Pending));
        drop(last);
        assert!(sender.is_closed());
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn checked_only_scoped_expiry_and_out_of_order_validation() -> Result<(), Failure> {
        let pool = Pool::default();
        let interval = Some(Duration::from_secs(10));
        let offline = |_slot| async { Err(Failure::Offline) };
        let first = pool
            .load(&1, (1, None), interval, |_slot| async { Ok(vec![1]) })
            .await?;
        assert!(matches!(
            pool.load(&1, (1, None), interval, offline).await,
            Err(Failure::Offline)
        ));
        let second = pool
            .load(&1, (1, None), interval, |_slot| async { Ok(vec![2]) })
            .await?;
        pool.remember(&1, &second.sample);
        pool.remember(&1, &first.sample);
        let hit = pool.load(&1, (2, None), interval, offline).await?;
        assert!(!hit.stale && Arc::ptr_eq(&hit.sample.bytes, &second.sample.bytes));
        assert!(matches!(
            pool.load(&2, (1, None), interval, offline).await,
            Err(Failure::Offline)
        ));
        assert!(matches!(
            pool.load(&1, (1, None), None, offline).await,
            Err(Failure::Offline)
        ));
        tokio::time::advance(Duration::from_secs(10)).await;
        let expired = pool.load(&1, (1, None), interval, offline).await?;
        assert!(expired.stale && Arc::ptr_eq(&expired.sample.bytes, &second.sample.bytes));
        for error in [
            Failure::Policy,
            Failure::Invalid,
            Failure::File,
            Failure::StaleRun,
        ] {
            assert!(
                matches!(pool.load(&1, (1,None), interval, move |_slot| async move { Err(error) }).await, Err(e) if e == error)
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn bounds_parallel_work_and_releases_slots_on_drop() -> Result<(), Failure> {
        let pool = Pool::default();
        let mut loads = Vec::new();
        for key in 0..=PARALLEL {
            let mut transfer = pool.join(&key, (1, None), |slot| async move {
                std::future::pending::<()>().await;
                drop(slot);
                Err(Failure::Cancelled)
            })?;
            assert!(matches!(futures_util::poll!(&mut transfer), Poll::Pending));
            loads.push(transfer);
        }
        assert_eq!(pool.slots.available_permits(), 0);
        drop(loads);
        assert_eq!(pool.slots.available_permits(), PARALLEL);
        Ok(())
    }
}
