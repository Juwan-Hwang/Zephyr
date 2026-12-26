//! Outer ownership survives a restart or rollback. The synchronous file lock
//! is scoped to one admission or publication and cannot escape the callback.
use super::{managed, providers, Admission, AppHandle, Delivery, Issue};
use crate::core_manager::core::{
    subscription::{lock_mode_for_overlay, ModeLockError},
    wait_for_start_lock, StartLockWait, CORE_START_LOCK,
};
use crate::kernel::supervisor::recovery::Failure;
use std::sync::{Arc, Mutex, TryLockError};

/// Drop the mode guard before the start guard. No entry point from a Prism
/// writer: callers acquire these before entering any synchronous file section.
#[must_use]
pub struct Lifecycle {
    _mode: tokio::sync::OwnedMutexGuard<()>,
    _start: tokio::sync::MutexGuard<'static, ()>,
    files: &'static Mutex<()>,
}

/// The receipt names the run published by this operation. A later read of
/// the foreground slot could already belong to a different operation.
#[derive(serde::Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum HandoffResult {
    Observing { run: super::RunRef },
    RolledBack { run: super::RunRef },
}

/// Admission has no effects on the live process. After the journal reaches
/// Applying the worker must either publish the verified run or reconcile it.
#[derive(Debug, PartialEq, Eq)]
pub enum HandoffError {
    Admission(managed::Error),
    Transition(Failure),
}

impl From<Failure> for HandoffError {
    fn from(failure: Failure) -> Self {
        Self::Transition(failure)
    }
}

pub struct Observation {
    pub current: Option<Arc<managed::Request>>,
    pub running: Option<providers::Running>,
}

impl Lifecycle {
    /// Preparation, downloads and all potentially long checks precede this.
    pub async fn acquire(app: &AppHandle) -> Result<Self, Issue> {
        let start = wait_for_start_lock(&CORE_START_LOCK, StartLockWait::Bounded)
            .await
            .ok_or(Issue::Busy)?;
        let mode = lock_mode_for_overlay(app)
            .await
            .map_err(|issue| match issue {
                ModeLockError::Busy(_) => Issue::Busy,
                ModeLockError::Unverified(_) => Issue::Unavailable,
            })?;
        Ok(Self {
            _mode: mode,
            _start: start,
            files: &crate::prism::pipeline::RUN_CONFIG_LOCK,
        })
    }

    /// Publish only revalidated, unchanged metadata under all three guards.
    pub fn retain<T>(
        &self,
        app: &AppHandle,
        admission: Admission,
        observe: impl FnOnce() -> Result<Observation, Issue>,
        begin: impl FnOnce(Delivery) -> Result<T, managed::Error>,
    ) -> Result<T, managed::Error> {
        self.with_config(|| {
            let observation = observe()?;
            let delivery = admission.admit_locked(
                app,
                observation.current.as_deref(),
                observation.running.as_ref(),
            )?;
            begin(delivery)
        })
    }

    pub fn with_config<T>(
        &self,
        publish: impl FnOnce() -> Result<T, managed::Error>,
    ) -> Result<T, managed::Error> {
        try_publish(self.files, publish)
    }

    pub(super) fn admit_retry<T>(
        &self,
        admit: impl FnOnce() -> Result<T, Failure>,
    ) -> Result<T, Failure> {
        try_admit_retry(self.files, admit)
    }
}

fn try_admit_retry<T>(
    files: &Mutex<()>,
    admit: impl FnOnce() -> Result<T, Failure>,
) -> Result<T, Failure> {
    // Only a lock miss before the callback can requeue an exit. In particular,
    // a failed journal write after charging a retry must remain frozen.
    try_publish(files, || Ok(admit())).map_err(|issue| {
        if issue == managed::Error::State(Issue::Busy) {
            Failure::Busy
        } else {
            Failure::Frozen
        }
    })?
}

fn try_publish<T>(
    files: &Mutex<()>,
    publish: impl FnOnce() -> Result<T, managed::Error>,
) -> Result<T, managed::Error> {
    let guard = files.try_lock().map_err(|error| match error {
        TryLockError::WouldBlock => Issue::Busy,
        TryLockError::Poisoned(_) => Issue::Unavailable,
    })?;
    let result = publish();
    drop(guard);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn only_contention_before_admission_may_retry_an_exit() {
        use crate::kernel::supervisor::retry::RetryRequest;
        use std::cell::Cell;
        for (case, expected, attempts, charges) in [
            ("released", Ok(()), 2, 1),
            ("stop", Err(Failure::Stopped), 2, 0),
            ("poisoned", Err(Failure::Frozen), 1, 0),
            ("uncertain", Err(Failure::Frozen), 1, 1),
            ("held", Err(Failure::Busy), 3, 0),
        ] {
            let files = Mutex::new(());
            if case == "poisoned" {
                let _ = std::panic::catch_unwind(|| {
                    let _guard = files.lock().unwrap();
                    panic!("interrupted config write");
                });
            }
            let rounds = Cell::new(0);
            let admitted = Cell::new(0);
            let stopped = Cell::new(false);
            let result = RetryRequest::reschedule(|| async {
                if rounds.get() > 0 {
                    assert!(files.try_lock().is_ok());
                }
                rounds.set(rounds.get() + 1);
                if stopped.get() {
                    return Err(Failure::Stopped);
                }
                let _writer = (case == "held"
                    || (rounds.get() == 1 && matches!(case, "released" | "stop")))
                .then(|| files.lock().unwrap());
                let outcome = try_admit_retry(&files, || {
                    admitted.set(admitted.get() + 1);
                    if case == "uncertain" {
                        Err(Failure::Frozen)
                    } else {
                        Ok(())
                    }
                });
                stopped.set(case == "stop");
                outcome
            })
            .await;
            assert_eq!(
                (result, rounds.get(), admitted.get()),
                (expected, attempts, charges),
                "{case}"
            );
        }
    }

    #[test]
    fn network_and_stop_epochs_invalidate_even_an_idle_plan() {
        let base = super::super::Base {
            instance: 17,
            stop_epoch: 4,
            network: 33,
            run: None,
        };
        assert_eq!(base.require(base), Ok(()));
        for changed in [
            super::super::Base {
                network: 34,
                ..base
            },
            super::super::Base {
                stop_epoch: 5,
                ..base
            },
            super::super::Base {
                instance: 18,
                ..base
            },
        ] {
            assert_eq!(base.require(changed), Err(Issue::Stale));
        }
    }

    #[test]
    fn competing_writer_cannot_enter_publication_or_wait_inside_prism() {
        let files = Mutex::new(());
        let mut entered = false;
        let first = try_publish(&files, || {
            let competing = try_publish(&files, || {
                entered = true;
                Ok(())
            });
            assert_eq!(competing, Err(managed::Error::State(Issue::Busy)));
            Err::<(), _>(managed::Error::State(Issue::Stale))
        });
        assert_eq!(first, Err(managed::Error::State(Issue::Stale)));
        assert!(!entered);
        assert!(try_publish(&files, || Ok(())).is_ok());
    }
}
