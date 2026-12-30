//! A scheduled download can update the active source, never choose a run.
use super::{
    cold, profile, providers::recovery::Binding, AppHandle, CoreState, Issue, RefreshRequest,
    RefreshStatus, RunRef,
};
use crate::{
    core_manager::core::session::{ManagedAccess, Mode},
    kernel::supervisor::{idle::RefreshHandle, ProcessOwner},
};
use std::{
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::Duration,
};
use tauri::Manager as _;
use zephyr_kernel::reload::{
    idle::{Decision, Refresh},
    ReloadCause,
};

static NEXT: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, serde::Serialize)]
struct Notice {
    run: RunRef,
    state: &'static str,
}

fn notify(app: &AppHandle, run: RunRef, state: &'static str) {
    crate::backend_event::emit_to_main(app, "kernel-refresh", Notice { run, state });
}

/// A queued refresh already re-reads every dependency at application time.
/// Never poll the old origins after a new source has been queued.
pub(crate) async fn rules(app: &AppHandle) {
    let Some(target) = Target::read(app) else {
        return;
    };
    let run = target.owner.run;
    let Some(audit) = target.ruleset(app) else {
        return;
    };
    if target.handle.pending().is_some() || super::native::startup::require_network(app).is_err() {
        return;
    }
    let access = target.access.clone();
    let binding = target.binding.clone();
    let Ok(Ok(())) = tokio::task::spawn_blocking(move || (access.authorize)(&binding)).await else {
        return;
    };
    let Ok(paths) = crate::core_manager::resolve_app_paths(app) else {
        return;
    };
    let Ok(policy) = super::providers::Policy::capture(
        app,
        target.binding.profile.clone(),
        paths.core_dir,
        std::collections::BTreeSet::new(),
        std::collections::BTreeSet::new(),
    ) else {
        return;
    };
    let store = app.state::<super::Previews>();
    let changed = store
        .dependencies
        .rules_changed(Arc::new(policy), run, audit)
        .await;
    if !matches!(changed, Ok(true)) || target.handle.pending().is_some() {
        return;
    }
    if Target::read(app).is_some_and(|live| {
        live.owner == target.owner && Arc::ptr_eq(&live.access.authorize, &target.access.authorize)
    }) {
        target.submit(app, ReloadCause::RuleSetRefresh);
    }
}

pub(super) async fn control(
    app: AppHandle,
    run: &crate::kernel::commands::ExpectedRun,
    request: RefreshRequest,
) -> Result<Option<RefreshStatus>, Issue> {
    let target = Target::read(&app)
        .filter(|target| run.matches(target.owner.run))
        .ok_or(Issue::Stale)?;
    match request {
        RefreshRequest::Status => (),
        RefreshRequest::Defer(id) => {
            if target.handle.defer(id) != Some(Decision::Deferred) {
                return Err(Issue::Stale);
            }
            notify(&app, target.owner.run, "changed");
        }
        RefreshRequest::Apply(id) => {
            if !matches!(target.handle.apply_now(id), Some(Decision::Apply(item)) if item.operation == id)
            {
                return Err(Issue::Stale);
            }
            target.apply(app, id).await?;
            return Ok(None);
        }
    }
    Ok(target
        .handle
        .status()
        .map(|(item, elapsed, deferred, warned)| RefreshStatus {
            operation: item.operation,
            seconds: elapsed.as_secs(),
            deferred,
            warned,
        }))
}

pub(crate) struct Target {
    owner: ProcessOwner,
    binding: Binding,
    access: ManagedAccess,
    handle: RefreshHandle,
}

impl Target {
    fn ruleset(&self, app: &AppHandle) -> Option<Arc<zephyr_kernel::managed::AuditedConfig>> {
        let slot = app.try_state::<CoreState>()?;
        let state = slot.0.lock().ok()?;
        let session = state.extension_session()?;
        let Mode::Managed { audited, .. } = &session.mode else {
            return None;
        };
        let audit = (session.owner == self.owner).then(|| Arc::clone(audited))?;
        drop(state);
        (!audit.manifest().is_empty()).then_some(audit)
    }

    fn read(app: &AppHandle) -> Option<Self> {
        let slot = app.try_state::<CoreState>()?;
        let state = slot.0.lock().ok()?;
        let session = state.extension_session()?;
        let owner = session.owner;
        if state.run_ref() != Some(owner.run) || state.runtime_reload_unconfirmed() {
            return None;
        }
        let (Mode::Managed {
            binding, access, ..
        }
        | Mode::Routed {
            binding, access, ..
        }) = &session.mode
        else {
            return None;
        };
        Some(Self {
            owner,
            binding: binding.clone(),
            access: access.clone(),
            handle: state.process()?.refresh_handle(owner.run),
        })
    }

    pub(crate) async fn capture(app: &AppHandle, name: &str) -> Option<Self> {
        let target = Self::read(app)?;
        if name != target.binding.profile {
            return None;
        }
        tokio::task::spawn_blocking(move || {
            (target.access.authorize)(&target.binding).ok()?;
            Some(target)
        })
        .await
        .ok()?
    }

    pub(crate) async fn saved(
        self,
        app: &AppHandle,
        name: &str,
        revision: [u8; 32],
        changed: bool,
    ) {
        if self.binding.profile != name {
            return;
        }
        let host = app.clone();
        let binding = self.binding.clone();
        let Ok(Ok(replacement)) =
            tokio::task::spawn_blocking(move || cold::after_save(&host, &binding, revision)).await
        else {
            notify(app, self.owner.run, "failed");
            return;
        };
        let slot = app.state::<CoreState>();
        if !slot.0.lock().is_ok_and(|mut core| {
            core.replace_refresh_access(self.owner, &self.access, replacement)
        }) {
            return;
        }
        if changed {
            self.submit(app, ReloadCause::SubscriptionUpdate);
        }
    }

    fn submit(self, app: &AppHandle, cause: ReloadCause) {
        let operation = NEXT.fetch_add(1, Ordering::Relaxed);
        let decision = self.handle.submit(Refresh { operation, cause });
        notify(
            app,
            self.owner.run,
            if decision.is_none() {
                "failed"
            } else {
                "changed"
            },
        );
        if decision != Some(Decision::Waiting) {
            return;
        }
        let host = app.clone();
        tauri::async_runtime::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(1)).await;
                match self.handle.tick_for(operation).await {
                    Some(Decision::Waiting) => (),
                    Some(Decision::Warn) => notify(&host, self.owner.run, "warning"),
                    Some(Decision::Apply(item)) if item.operation == operation => {
                        let _ = self.apply(host, operation).await;
                        return;
                    }
                    _ => return,
                }
            }
        });
    }

    async fn apply(self, app: AppHandle, operation: u64) -> Result<(), Issue> {
        notify(&app, self.owner.run, "applying");
        let result = profile::refresh(app.clone(), self.owner.run, self.binding).await;
        if result.is_err() {
            let _ = self.handle.failed(operation);
        }
        notify(
            &app,
            self.owner.run,
            if result.is_ok() {
                "observing"
            } else {
                "failed"
            },
        );
        result
    }
}
