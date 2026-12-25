//! Outer ownership survives a restart or rollback. The synchronous file lock
//! is scoped to one admission or publication and cannot escape the callback.
use super::{managed, providers, Admission, AppHandle, Delivery, Issue};
use crate::core_manager::core::{
    subscription::lock_mode_for_overlay, wait_for_start_lock, StartLockWait, CORE_START_LOCK,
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

pub enum HandoffResult {
    Observing,
    RolledBack,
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
            .map_err(|_reason| Issue::Busy)?;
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
