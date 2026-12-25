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
    BodyLimit,
    File,
    Cancelled,
    StaleRun,
    Expired,
}

#[derive(Clone)]
pub(super) struct Sample {
    pub bytes: Arc<[u8]>,
    pub fetched: Instant,
    sequence: u64,
}

pub(super) struct Loaded {
    interval: Option<Duration>,
    pub sample: Sample,
    /// The exact pinned bytes must be confirmed before a stale plan can run.
    pub stale: bool,
}

/// Freeze the list shown for consent. Approval of one stale dependency
/// cannot silently cover another that expires while the preview is open.
pub(super) struct Freshness {
    pub stale: Vec<Instant>,
    pub deadline: Option<Instant>,
}

impl Freshness {
    pub fn capture<'a>(items: impl Iterator<Item = &'a Loaded>) -> Self {
        let now = Instant::now();
        let mut stale = Vec::new();
        let mut deadline = None;
        for item in items {
            let fetched = item.sample.fetched;
            let Some(interval) = item.interval else {
                continue;
            };
            if let Some(end) = fetched
                .checked_add(interval)
                .filter(|end| !item.stale && *end > now)
            {
                deadline = Some(deadline.map_or(end, |old: Instant| old.min(end)));
            } else {
                stale.push(fetched);
            }
        }
        Self { stale, deadline }
    }

    pub fn require(&self, accepted_stale: bool) -> Result<(), Failure> {
        if self.deadline.is_some_and(|end| Instant::now() >= end) {
            return Err(Failure::Expired);
        }
        if !accepted_stale && !self.stale.is_empty() {
            return Err(Failure::Offline);
        }
        Ok(())
    }
}

type Transfer = BoxFuture<'static, Result<Sample, Failure>>;
pub(super) type Flight = (u64, Option<u64>);
struct Index<K> {
    // Only share transfers that will stop at the same byte boundary.
    pending: BTreeMap<(Flight, K, u64), WeakShared<Transfer>>,
    checked: BTreeMap<K, Sample>,
    sequence: u64,
    evicted_through: u64,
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
                evicted_through: 0,
                size: 0,
            }),
            slots: Arc::new(Semaphore::new(PARALLEL)),
        }
    }
}

impl<K: Ord + Clone + Send + Sync> Pool<K> {
    fn join<F, Fut>(
        &self,
        key: &K,
        flight: Flight,
        max_bytes: u64,
        fetch: F,
    ) -> Result<Shared<Transfer>, Failure>
    where
        F: FnOnce(OwnedSemaphorePermit) -> Fut + Send + 'static,
        Fut: Future<Output = Result<Vec<u8>, Failure>> + Send,
    {
        let mut index = self.index.lock().map_err(|_e| Failure::Busy)?;
        let pending_key = (flight, key.clone(), max_bytes);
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
            if bytes.len() as u64 > max_bytes {
                return Err(Failure::BodyLimit);
            }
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
        max_bytes: u64,
        fetch: F,
    ) -> Result<Loaded, Failure>
    where
        F: FnOnce(OwnedSemaphorePermit) -> Fut + Send + 'static,
        Fut: Future<Output = Result<Vec<u8>, Failure>> + Send,
    {
        let Some(duration) = interval else {
            let bytes = fetch(
                Arc::clone(&self.slots)
                    .acquire_owned()
                    .await
                    .map_err(|_e| Failure::Busy)?,
            )
            .await?;
            if bytes.is_empty() {
                return Err(Failure::Invalid);
            }
            return Ok(Loaded {
                interval,
                sample: Sample {
                    bytes: bytes.into(),
                    fetched: Instant::now(),
                    sequence: 0,
                },
                stale: false,
            });
        };
        let previous = self
            .index
            .lock()
            .map_err(|_e| Failure::Busy)?
            .checked
            .get(key)
            .filter(|sample| sample.bytes.len() as u64 <= max_bytes)
            .cloned();
        if let Some(sample) = previous.as_ref() {
            if sample.fetched.elapsed() < duration {
                return Ok(Loaded {
                    interval,
                    sample: sample.clone(),
                    stale: false,
                });
            }
        }
        match self.join(key, flight, max_bytes, fetch)?.await {
            Ok(sample) => Ok(Loaded {
                interval,
                sample,
                stale: false,
            }),
            Err(Failure::Offline) => Ok(Loaded {
                interval,
                sample: previous.ok_or(Failure::Offline)?,
                stale: true,
            }),
            Err(error) => Err(error),
        }
    }

    /// Promote only after the complete target self-check. Late checks cannot
    /// replace newer bytes. Eviction never invalidates a plan's owning Arc.
    pub fn remember(&self, key: &K, sample: &Sample) {
        self.insert(key, sample, MAX_ENTRIES, CAPACITY);
    }

    fn insert(&self, key: &K, sample: &Sample, entries: usize, capacity: usize) {
        let Ok(mut index) = self.index.lock() else {
            return;
        };
        if sample.sequence <= index.evicted_through
            || sample.bytes.len() > capacity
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
        while index.checked.len() >= entries || index.size + sample.bytes.len() > capacity {
            let oldest = index
                .checked
                .iter()
                .min_by_key(|(_, item)| item.sequence)
                .map(|(k, _)| k.clone());
            if oldest
                .as_ref()
                .and_then(|k| index.checked.get(k))
                .is_some_and(|v| v.sequence >= sample.sequence)
            {
                index.evicted_through = sample.sequence;
                return;
            }
            let Some(old) = oldest.and_then(|k| index.checked.remove(&k)) else {
                return;
            };
            // Bounded high-water mark. This can skip caching an unrelated
            // slow check, but cannot resurrect a superseded sample.
            index.evicted_through = index.evicted_through.max(old.sequence);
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
    async fn budgets_isolate_flights_and_apply_to_fresh_and_stale_hits() -> Result<(), Failure> {
        let pool = Pool::default();
        let flight = (1, None);
        let interval = Some(Duration::from_secs(60));
        let (send, receive) = tokio::sync::oneshot::channel();
        let mut strict = Box::pin(pool.load(&1, flight, interval, 1, move |_| async move {
            receive.await.map_err(|_e| Failure::Cancelled)
        }));
        assert!(matches!(futures_util::poll!(&mut strict), Poll::Pending));
        let mut other = Box::pin(pool.load(&1, flight, interval, 2, |_| async { Ok(vec![1, 2]) }));
        let Poll::Ready(Ok(loaded)) = futures_util::poll!(&mut other) else {
            return Err(Failure::Busy);
        };
        send.send(vec![1, 2]).map_err(|_e| Failure::Cancelled)?;
        assert!(matches!(strict.await, Err(Failure::BodyLimit)));
        pool.remember(&1, &loaded.sample);
        let offline = |_| async { Err(Failure::Offline) };
        for freshness in [interval, Some(Duration::ZERO)] {
            assert!(matches!(
                pool.load(&1, flight, freshness, 1, offline).await,
                Err(Failure::Offline)
            ));
            let hit = pool.load(&1, flight, freshness, 2, offline).await?;
            assert_eq!(&*hit.sample.bytes, &[1, 2]);
        }
        Ok(())
    }

    #[tokio::test]
    async fn file_read_after_replacement_or_deletion_cannot_join_old_read() -> Result<(), Failure> {
        let pool = Pool::default();
        let (send, receive) = tokio::sync::oneshot::channel();
        let mut old =
            Box::pin(
                pool.load(&1, (1, None), None, u64::MAX, move |_permit| async move {
                    receive.await.map_err(|_e| Failure::Cancelled)
                }),
            );
        assert!(matches!(futures_util::poll!(&mut old), Poll::Pending));
        send.send(vec![1]).map_err(|_e| Failure::Cancelled)?;
        for flight in [(1, None), (2, None)] {
            let current = pool
                .load(&1, flight, None, u64::MAX, |_| async { Ok(vec![2]) })
                .await?;
            assert_eq!(&*current.sample.bytes, &[2]);
            assert!(matches!(
                pool.load(&1, flight, None, u64::MAX, |_| async { Err(Failure::File) })
                    .await,
                Err(Failure::File)
            ));
        }
        assert_eq!(&*old.await?.sample.bytes, &[1]);
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn eviction_cannot_resurrect_a_delayed_check() -> Result<(), Failure> {
        for (entries, capacity) in [(1, 20), (20, 1)] {
            let pool = Pool::default();
            let interval = Some(Duration::from_secs(10));
            let flight = (1, None);
            let old = pool
                .load(&1, flight, interval, u64::MAX, |_| async { Ok(vec![1]) })
                .await?;
            let new = pool
                .load(&1, flight, interval, u64::MAX, |_| async { Ok(vec![2]) })
                .await?;
            pool.insert(&1, &new.sample, entries, capacity);
            let other = pool
                .load(&2, flight, interval, u64::MAX, |_| async { Ok(vec![3]) })
                .await?;
            pool.insert(&2, &other.sample, entries, capacity);
            pool.remember(&1, &old.sample);
            assert!(matches!(
                pool.load(&1, flight, interval, u64::MAX, |_| async {
                    Err(Failure::Offline)
                })
                .await,
                Err(Failure::Offline)
            ));
            let refreshed = pool
                .load(&1, flight, interval, u64::MAX, |_| async { Ok(vec![4]) })
                .await?;
            pool.remember(&1, &refreshed.sample);
            let hit = pool
                .load(&1, flight, interval, u64::MAX, |_| async {
                    Err(Failure::Offline)
                })
                .await?;
            assert_eq!(&*hit.sample.bytes, &[4]);
        }
        Ok(())
    }

    #[tokio::test]
    async fn first_waiter_can_leave_and_last_waiter_cancels() -> Result<(), Failure> {
        let pool = Pool::default();
        let interval = Some(Duration::from_secs(10));
        let (send, receive) = tokio::sync::oneshot::channel();
        let mut first = Box::pin(pool.load(
            &1,
            (1, None),
            interval,
            u64::MAX,
            move |_permit| async move { receive.await.map_err(|_e| Failure::Cancelled) },
        ));
        assert!(matches!(futures_util::poll!(&mut first), Poll::Pending));
        let mut second = Box::pin(
            pool.load(&1, (1, None), interval, u64::MAX, |_permit| async {
                Err(Failure::Invalid)
            }),
        );
        assert!(matches!(futures_util::poll!(&mut second), Poll::Pending));
        let newer = pool
            .load(&1, (2, None), interval, u64::MAX, |_permit| async {
                Ok(vec![9])
            })
            .await?;
        assert_eq!(&*newer.sample.bytes, &[9]);
        drop(first);
        send.send(vec![7]).map_err(|_e| Failure::Cancelled)?;
        assert_eq!(&*second.await?.sample.bytes, &[7]);
        let (sender, receiver) = tokio::sync::oneshot::channel();
        let mut last = Box::pin(pool.load(
            &2,
            (1, None),
            interval,
            u64::MAX,
            move |_permit| async move { receiver.await.map_err(|_e| Failure::Cancelled) },
        ));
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
            .load(&1, (1, None), interval, u64::MAX, |_slot| async {
                Ok(vec![1])
            })
            .await?;
        assert!(matches!(
            pool.load(&1, (1, None), interval, u64::MAX, offline).await,
            Err(Failure::Offline)
        ));
        let second = pool
            .load(&1, (1, None), interval, u64::MAX, |_slot| async {
                Ok(vec![2])
            })
            .await?;
        pool.remember(&1, &second.sample);
        pool.remember(&1, &first.sample);
        let hit = pool
            .load(&1, (2, None), interval, u64::MAX, offline)
            .await?;
        assert!(!hit.stale && Arc::ptr_eq(&hit.sample.bytes, &second.sample.bytes));
        assert!(matches!(
            pool.load(&2, (1, None), interval, u64::MAX, offline).await,
            Err(Failure::Offline)
        ));
        assert!(matches!(
            pool.load(&1, (1, None), None, u64::MAX, offline).await,
            Err(Failure::Offline)
        ));
        tokio::time::advance(Duration::from_secs(10)).await;
        let expired = pool
            .load(&1, (1, None), interval, u64::MAX, offline)
            .await?;
        assert!(expired.stale && Arc::ptr_eq(&expired.sample.bytes, &second.sample.bytes));
        for error in [
            Failure::Policy,
            Failure::Invalid,
            Failure::BodyLimit,
            Failure::File,
            Failure::StaleRun,
        ] {
            assert!(
                matches!(pool.load(&1, (1,None), interval, u64::MAX, move |_slot| async move { Err(error) }).await, Err(e) if e == error)
            );
        }
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn consent_is_limited_to_disclosed_stale_entries() -> Result<(), Failure> {
        let pool = Pool::default();
        let fetch = |_| async { Ok(vec![1]) };
        let flight = (1, None);
        let interval = Some(Duration::from_secs(10));
        let first = pool.load(&1, flight, interval, u64::MAX, fetch).await?;
        pool.remember(&1, &first.sample);
        tokio::time::advance(Duration::from_secs(12)).await;
        let stale = pool
            .load(&1, flight, interval, u64::MAX, |_| async {
                Err(Failure::Offline)
            })
            .await?;
        let other = pool.load(&2, flight, interval, u64::MAX, fetch).await?;
        let file = pool.load(&3, flight, None, u64::MAX, fetch).await?;
        let review = || Freshness::capture([&stale, &other, &file].into_iter());
        let approval = review();
        assert_eq!(approval.stale.len(), 1);
        assert_eq!(approval.require(false), Err(Failure::Offline));
        approval.require(true)?;
        tokio::time::advance(Duration::from_secs(10)).await;
        assert_eq!(approval.require(true), Err(Failure::Expired));
        let revised = review();
        assert_eq!(revised.stale.len(), 2);
        assert!(revised.deadline.is_none());
        assert_eq!(revised.require(false), Err(Failure::Offline));
        revised.require(true)
    }

    #[tokio::test]
    async fn bounds_parallel_work_and_releases_slots_on_drop() -> Result<(), Failure> {
        let pool = Pool::default();
        let mut loads = Vec::new();
        for key in 0..=PARALLEL {
            let mut transfer = pool.join(&key, (1, None), u64::MAX, |slot| async move {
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
