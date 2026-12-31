//! Outer ownership survives a restart or rollback. The synchronous file lock
//! is scoped to one admission or publication and cannot escape the callback.
use super::{managed, providers, Admission, AppHandle, Delivery, Issue};
use crate::core_manager::core::{
    subscription::{lock_mode_for_overlay, ModeLockError},
    tun_manager, wait_for_start_lock, StartLockWait, CORE_START_LOCK,
};
use crate::kernel::supervisor::recovery::Failure;
use std::sync::{Arc, Mutex, TryLockError};
use tauri::Manager as _;
use zephyr_kernel::{control::Fact, KernelKind};

/// The desktop must remain ordinary even when a separate host owns the
/// device. The legacy TUN flag belongs to the bundled core, never the host.
pub(super) fn desktop(app: &AppHandle) -> Result<(), Issue> {
    if tun_manager::is_tun_toggling() || !crate::sys_proxy::ownership_absent(app) {
        return Err(Issue::Unconfirmed);
    }
    // Hosted platforms authorize the current device in Foreground::read, not from
    // the UI flag. Rollback can run after the previous handle has exited.
    #[cfg(not(any(windows, target_os = "macos")))]
    if tun_manager::is_tun_mode() {
        return Err(Issue::Unconfirmed);
    }
    zephyr_kernel_install::check_native_privileges().map_err(|_error| Issue::Privilege)
}

/// Only explicit, consented requests call this on a worker. The caller must
/// recheck its plan after the OS dialog, before any lifecycle mutation.
#[cfg(target_os = "macos")]
pub(super) fn authorize_host() -> Result<(), Issue> {
    use zephyr_service::{client_error::ClientError, darwin::peer::Desktop};
    let caller = Desktop::caller().map_err(|_identity| Issue::Privilege)?;
    caller.authorize().map(drop).map_err(|err| match err {
        ClientError::AccessDenied => Issue::Cancelled,
        _ => Issue::Privilege,
    })
}

#[derive(Clone, Copy)]
enum Foreground {
    Idle,
    Ordinary,
    Bundled,
    BundledTun,
    Hosted,
}

impl Foreground {
    fn read(core: &super::CoreData) -> Result<Self, Issue> {
        if core.runtime_reload_unconfirmed() {
            return Err(Issue::Unconfirmed);
        }
        let tun = core.runtime_facts().tun_enabled;
        #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
        if let Some(session) = core.extension_session() {
            if let crate::core_manager::core::session::Mode::Managed {
                binding, audited, ..
            } = &session.mode
            {
                if binding.elevated || audited.private_tun().is_some() {
                    // A dead child still owns its slot while its exact exit is
                    // being retried. Liveness is checked by the lifecycle owner.
                    if !binding.elevated
                        || providers::hosted_tun(audited).is_none()
                        || core.kernel() != binding.build.kind
                        || core.instance_revision() != session.owner.run.instance
                        || session.owner.run.durable().ok() != Some(session.snapshot.run)
                        || core.process().is_none()
                        || tun != Fact::Observed(true)
                    {
                        return Err(Issue::Unconfirmed);
                    }
                    return Ok(Self::Hosted);
                }
            }
        }
        if core.kernel() == KernelKind::Mihomo
            && core.extension_session().is_none()
            && core.process().is_some()
            && core.run_ref().is_some()
        {
            #[cfg(any(windows, target_os = "macos"))]
            let service = core
                .process()
                .and_then(|child| child.bundled_service(core.run_ref()?))
                .ok_or(Issue::Unconfirmed)?;
            #[cfg(not(any(windows, target_os = "macos")))]
            let service = false;
            return Self::bundled(service, tun.confirmed());
        }
        if tun.confirmed() == Some(true) {
            return Err(Issue::Unconfirmed);
        }
        if core.run_ref().is_none() && core.process().is_none() && core.started_at().is_none() {
            Ok(Self::Idle)
        } else {
            Ok(Self::Ordinary)
        }
    }

    fn bundled(service: bool, enabled: Option<bool>) -> Result<Self, Issue> {
        if enabled.is_some_and(|value| value != service) {
            return Err(Issue::Unconfirmed);
        }
        Ok(if service {
            Self::BundledTun
        } else {
            Self::Bundled
        })
    }

    const fn permits(self, elevated: bool) -> bool {
        match self {
            Self::Idle => true,
            Self::Ordinary | Self::Bundled => !elevated,
            Self::BundledTun => false,
            Self::Hosted => elevated,
        }
    }

    const fn permits_crossing(self, target: KernelKind, elevated: bool) -> bool {
        matches!(
            (self, target, elevated),
            (Self::Bundled | Self::BundledTun, KernelKind::SingBox, true)
                | (Self::Hosted, KernelKind::Mihomo, false)
        )
    }
}

fn foreground(app: &AppHandle, elevated: bool) -> Result<Foreground, Issue> {
    desktop(app)?;
    if elevated && !cfg!(any(windows, target_os = "macos")) {
        return Err(Issue::Privilege);
    }
    let state = app.state::<super::CoreState>();
    let core = state.0.lock().map_err(|_lock| Issue::Unavailable)?;
    let slot = Foreground::read(&core);
    drop(core);
    slot
}

#[cfg(any(target_os = "linux", windows, target_os = "macos"))]
pub(super) fn bundled_source(app: &AppHandle) -> Result<bool, Issue> {
    match foreground(app, false)? {
        Foreground::Bundled => Ok(false),
        Foreground::BundledTun => Ok(true),
        Foreground::Idle | Foreground::Ordinary | Foreground::Hosted => Err(Issue::Unconfirmed),
    }
}

/// Raw native, refresh and recovery do not carry a profile-change grant.
pub(super) fn eligible(app: &AppHandle, elevated: bool) -> Result<(), Issue> {
    foreground(app, elevated)?
        .permits(elevated)
        .then_some(())
        .ok_or(Issue::Unconfirmed)
}

/// Return whether the outgoing process owns the device. A switch only
/// authorizes preparation; Origin still has to prove the exact predecessor.
fn transition(
    app: &AppHandle,
    target: KernelKind,
    elevated: bool,
    crossing: bool,
) -> Result<bool, Issue> {
    let slot = foreground(app, elevated)?;
    if slot.permits(elevated) || (crossing && slot.permits_crossing(target, elevated)) {
        Ok(matches!(slot, Foreground::Hosted | Foreground::BundledTun))
    } else {
        Err(Issue::Unconfirmed)
    }
}

pub(super) fn request(app: &AppHandle, plan: &managed::Request) -> Result<bool, Issue> {
    let crossing = plan.device_switch()
        || (plan.intent == managed::Intent::Activate
            && plan.build.is_none()
            && plan.selection_revision.is_none()
            && matches!(plan.input.selections, providers::Selections::Profile(_))
            && (plan.activation.is_some() || plan.target == KernelKind::Mihomo));
    transition(app, plan.target, plan.input.launch.elevated, crossing)
}

pub(super) fn return_to_bundled(
    app: &AppHandle,
    reversal: Option<&providers::recovery::Binding>,
) -> Result<bool, Issue> {
    let crossing = reversal.is_some_and(|saved| {
        saved.elevated
            && saved.build.kind == KernelKind::SingBox
            && (saved.activation.is_some() || saved.selection_revision.is_some())
    });
    transition(app, KernelKind::Mihomo, false, crossing)
}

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

    #[test]
    fn managed_tun_crossing_is_limited_to_bundled_and_hosted_processes() {
        for (slot, ordinary, hosted) in [
            (Foreground::Idle, true, true),
            (Foreground::Ordinary, true, false),
            (Foreground::Bundled, true, false),
            (Foreground::BundledTun, false, false),
            (Foreground::Hosted, false, true),
        ] {
            assert_eq!(slot.permits(false), ordinary);
            assert_eq!(slot.permits(true), hosted);
        }
        assert!(Foreground::Bundled.permits_crossing(KernelKind::SingBox, true));
        assert!(Foreground::BundledTun.permits_crossing(KernelKind::SingBox, true));
        assert!(!Foreground::BundledTun.permits_crossing(KernelKind::SingBox, false));
        assert!(!Foreground::BundledTun.permits_crossing(KernelKind::Mihomo, false));
        assert!(Foreground::bundled(true, Some(false)).is_err());
        assert!(Foreground::bundled(false, Some(true)).is_err());
        assert!(matches!(
            Foreground::bundled(true, None),
            Ok(Foreground::BundledTun)
        ));
        assert!(Foreground::Hosted.permits_crossing(KernelKind::Mihomo, false));
        assert!(!Foreground::Ordinary.permits_crossing(KernelKind::SingBox, true));
        assert!(!Foreground::Bundled.permits_crossing(KernelKind::Xray, true));
        assert!(!Foreground::Hosted.permits_crossing(KernelKind::SingBox, false));
        let mut core = super::super::CoreData::new();
        assert!(Foreground::read(&core).unwrap().permits(true));
        // A positive TUN fact without an authenticated delivery isn't a grant.
        core.set_runtime_facts(zephyr_kernel::control::RuntimeFacts {
            tun_enabled: Fact::Observed(true),
            ..zephyr_kernel::control::RuntimeFacts::UNKNOWN
        });
        assert!(matches!(Foreground::read(&core), Err(Issue::Unconfirmed)));
        crate::core_manager::core::core_process::clear_stopped_core_state(&mut core);
        assert!(matches!(Foreground::read(&core), Ok(Foreground::Idle)));
        core.set_started_at(Some(std::time::Instant::now()));
        assert!(matches!(Foreground::read(&core), Ok(Foreground::Ordinary)));
        let local = Foreground::bundled(false, Some(false)).unwrap();
        assert!(local.permits_crossing(KernelKind::SingBox, true));
    }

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
