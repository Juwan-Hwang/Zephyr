//! A scheduled download can update the active source, never choose a run.
use super::{
    cold, profile, providers::recovery::Binding, AppHandle, CoreState, Issue, RefreshRequest,
    RefreshStatus, RunRef,
};
use crate::{
    core_manager::core::session::{ManagedAccess, Mode},
    kernel::supervisor::{idle::RefreshHandle, recovery::managed::ManagedRun, ProcessOwner},
};
use sha2::{Digest as _, Sha256};
use std::{io, path::Path};
use std::{
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::Duration,
};
use tauri::Manager as _;
use zephyr_kernel::reload::{
    idle::{Decision, Refresh, RestartIntent},
    ReloadCause,
};
use zephyr_kernel_install::recovery::{ScheduledSource, Store};
use zephyr_kernel_install::ProfileRevision;

static NEXT: AtomicU64 = AtomicU64::new(1);

fn stamp(binding: &Binding) -> io::Result<[u8; 32]> {
    Ok(Sha256::digest(serde_json::to_vec(binding)?).into())
}

/// Even an inactive scheduled target must be rechecked at commit. A manual
/// download carries no `ScheduledSave` at all.
pub(crate) struct ScheduledSave(Option<(ProcessOwner, ManagedAccess)>);

pub(crate) struct Saving {
    store: Store,
    key: [u8; 32],
    owner: zephyr_kernel::recovery::Run,
    binding: [u8; 32],
    target: Target,
    source: ProfileRevision,
    staged: Option<ProfileRevision>,
    backup: Option<ProfileRevision>,
    previous: [u8; 32],
    next: [u8; 32],
}

impl ScheduledSave {
    pub(crate) fn new(target: Option<&Target>) -> Self {
        Self(target.map(|live| (live.owner, live.access.clone())))
    }

    pub(crate) fn prepare(
        self,
        app: &AppHandle,
        home: &Path,
        name: &str,
        next: [u8; 32],
    ) -> io::Result<Option<Saving>> {
        let denied = || io::Error::from(io::ErrorKind::PermissionDenied);
        let Some((owner, access)) = self.0 else {
            // Target::read also returns None for unconfirmed sessions. These
            // still own their source, including aliases on insensitive volumes.
            let slot = app.try_state::<CoreState>().ok_or_else(denied)?;
            let active = slot
                .0
                .lock()
                .map_err(|_lock| denied())?
                .extension_session()
                .and_then(|session| session.mode.binding())
                .map(|binding| binding.profile.clone());
            if let Some(profile) = active {
                require_distinct(home, &profile, name)?;
            }
            return Ok(None);
        };
        let live = Target::read(app).ok_or_else(denied)?;
        if name != live.binding.profile
            || live.owner != owner
            || !Arc::ptr_eq(&live.access.authorize, &access.authorize)
        {
            return Err(denied());
        }
        let (text, file) = cold::read_profile(home, name, &|| true)?;
        (access.authorize)(&live.binding)?;
        file.revalidate(home, &|| true)?;
        let root = super::install::root(app).map_err(|_paths| denied())?;
        Ok(Some(Saving {
            store: Store::existing(&root)?.ok_or_else(denied)?,
            key: crate::core_manager::core::crypto::kernel_snapshot_key().ok_or_else(denied)?,
            owner: owner.run.durable().map_err(|_session| denied())?,
            binding: stamp(&live.binding)?,
            target: live,
            source: file.into_profile_revision(),
            staged: None,
            backup: None,
            previous: Sha256::digest(text.as_bytes()).into(),
            next,
        }))
    }
}

fn require_distinct(home: &Path, active: &str, name: &str) -> io::Result<()> {
    if active == name || home.join(active).canonicalize()? == home.join(name).canonicalize()? {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(())
}

#[test]
fn inactive_save_requires_a_provably_distinct_entry() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let home = dir.path();
    std::fs::write(home.join("active.yaml"), "current")?;
    std::fs::write(home.join("other.yaml"), "other")?;
    require_distinct(home, "active.yaml", "other.yaml")?;
    for name in ["active.yaml", "ACTIVE.yaml", "missing.yaml"] {
        assert!(require_distinct(home, "active.yaml", name).is_err());
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink("active.yaml", home.join("alias.yaml"))?;
        assert!(require_distinct(home, "active.yaml", "alias.yaml").is_err());
    }
    Ok(())
}

impl Saving {
    pub(crate) fn stage(&mut self, temp: &Path, bytes: &[u8]) -> io::Result<()> {
        self.staged = Some(ProfileRevision::stage(temp, bytes)?);
        Ok(())
    }

    fn record(&mut self, before: [u8; 32], after: [u8; 32]) -> io::Result<()> {
        self.store.schedule_source(
            &self.key,
            self.owner,
            self.binding,
            self.target.binding.source_revision,
            before,
            after,
        )
    }

    pub(crate) fn backup(&mut self, home: &Path, name: &str, backup: &Path) -> io::Result<()> {
        let bytes =
            zephyr_kernel_install::read_provider_file(home, name, 32 * 1024 * 1024, &|| true)?;
        let file = zephyr_kernel_install::ProviderFile::verify(
            home,
            name,
            Sha256::digest(&bytes).into(),
            &|| true,
        )?;
        if file.into_profile_revision() != self.source {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        self.staged
            .as_ref()
            .ok_or(io::ErrorKind::InvalidInput)?
            .confirm(home)?;
        self.backup = Some(ProfileRevision::stage(backup, &bytes)?);
        let checked = self
            .record(self.previous, self.next)
            .and_then(|()| self.source.confirm(home));
        if checked.is_err() {
            let _ = std::fs::remove_file(backup);
        }
        checked
    }

    pub(crate) fn can_restore(&self, home: &Path) -> io::Result<()> {
        let denied = io::ErrorKind::PermissionDenied;
        self.backup.as_ref().ok_or(denied)?.confirm(home)?;
        let (_, current) = cold::read_profile(home, &self.target.binding.profile, &|| true)?;
        if !self
            .staged
            .as_ref()
            .ok_or(denied)?
            .moved_to(&current.into_profile_revision())
        {
            return Err(denied.into());
        }
        Ok(())
    }

    pub(crate) fn unchanged(&mut self, home: &Path) -> io::Result<()> {
        self.source.confirm(home)?;
        self.record(self.previous, self.previous)
    }

    /// The metadata lock must be released before policy reads the profile
    /// override. Keep the start and transform locks through the access swap.
    pub(crate) fn finish(
        mut self,
        app: &AppHandle,
        home: &Path,
        committed: bool,
    ) -> io::Result<Target> {
        let (expected, staged) = if committed {
            (self.next, self.staged.as_ref())
        } else {
            (self.previous, self.backup.as_ref())
        };
        let published = staged.ok_or(io::ErrorKind::PermissionDenied)?;
        let replacement = cold::after_save(app, &self.target.binding, expected, Some(published))?;
        // On sync failure the prior two-outcome record remains authoritative.
        #[cfg(unix)]
        let durable = std::fs::File::open(home)
            .and_then(|dir| dir.sync_all())
            .is_ok();
        #[cfg(windows)]
        let durable = {
            let _ = home; // replace_synced uses a write-through move.
            true
        };
        if durable {
            let _ = self.record(expected, expected);
        }
        (replacement.authorize)(&self.target.binding)?;
        let slot = app.state::<CoreState>();
        if !slot.0.lock().is_ok_and(|mut core| {
            core.replace_refresh_access(self.target.owner, &self.target.access, replacement.clone())
        }) {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        self.target.access = replacement;
        Ok(self.target)
    }
}

pub(super) fn resume(
    app: &AppHandle,
    binding: &Binding,
    pending: &ScheduledSource,
    active: &dyn Fn() -> bool,
) -> io::Result<(ManagedAccess, bool)> {
    let paths = crate::core_manager::resolve_app_paths(app).map_err(io::Error::other)?;
    let (text, _) = cold::read_profile(&paths.profiles_dir, &binding.profile, active)?;
    let disk = Sha256::digest(text.as_bytes()).into();
    if !pending.permits(stamp(binding)?, disk) {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok((
        cold::after_save(app, binding, disk, None)?,
        disk != binding.source_revision,
    ))
}

pub(super) fn requeue(app: &AppHandle, binding: &Binding) {
    if let Some(target) = Target::read(app).filter(|target| target.binding == *binding) {
        target.submit(app, ReloadCause::SubscriptionUpdate);
    }
}

pub(super) struct Interrupted {
    snapshot: zephyr_kernel::recovery::Snapshot,
    binding: Binding,
    intent: RestartIntent,
}

impl Interrupted {
    pub(super) fn capture(
        app: &AppHandle,
        snapshot: zephyr_kernel::recovery::Snapshot,
        expected: &ManagedAccess,
    ) -> Option<Self> {
        let slot = app.state::<CoreState>();
        let state = slot.0.lock().ok()?;
        let session = state.extension_session()?;
        let (binding, access) = session.mode.refresh_access()?;
        if session.snapshot != snapshot
            || state.run_ref() != Some(session.owner.run)
            || !Arc::ptr_eq(&access.authorize, &expected.authorize)
        {
            return None;
        }
        Some(Self {
            snapshot,
            binding: binding.clone(),
            intent: state.process()?.interrupted_refresh(session.owner.run)?,
        })
    }

    // Populate the new queue before any scheduler or UI can observe the slot.
    pub(super) fn restore(self, live: &ManagedRun) -> Option<(u64, Decision)> {
        if live.snapshot.id != self.snapshot.id
            || live.snapshot.run.session != self.snapshot.run.session
            || live.binding != self.binding
        {
            return None;
        }
        live.child
            .refresh_handle(live.owner.run)
            .restore(self.intent)
    }
}

pub(super) fn restarted(app: &AppHandle, owner: ProcessOwner, operation: u64, decision: Decision) {
    if let Some(target) = Target::read(app).filter(|target| target.owner == owner) {
        target.schedule(app, operation, Some(decision));
    }
}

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
        let (binding, access) = session.mode.refresh_access()?;
        Some(Self {
            owner,
            binding: binding.clone(),
            access: access.clone(),
            handle: state.process()?.refresh_handle(owner.run),
        })
    }

    pub(crate) async fn capture(app: &AppHandle, name: &str) -> io::Result<Option<Self>> {
        let Some(target) = Self::read(app).filter(|target| target.binding.profile == name) else {
            return Ok(None);
        };
        tokio::task::spawn_blocking(move || {
            (target.access.authorize)(&target.binding)?;
            Ok(Some(target))
        })
        .await
        .map_err(io::Error::other)?
    }

    pub(crate) fn saved(self, app: &AppHandle, name: &str, revision: [u8; 32], changed: bool) {
        if self.binding.profile != name
            || !Self::read(app).is_some_and(|live| {
                live.owner == self.owner
                    && Arc::ptr_eq(&live.access.authorize, &self.access.authorize)
            })
        {
            return;
        }
        if changed || (revision != self.binding.source_revision && !self.handle.has_intent()) {
            self.submit(app, ReloadCause::SubscriptionUpdate);
        }
    }

    fn submit(self, app: &AppHandle, cause: ReloadCause) {
        let operation = NEXT.fetch_add(1, Ordering::Relaxed);
        let decision = self.handle.submit(Refresh { operation, cause });
        self.schedule(app, operation, decision);
    }

    fn schedule(self, app: &AppHandle, operation: u64, decision: Option<Decision>) {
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
            match result {
                Ok(()) => "observing",
                Err(Issue::Selection) => "reselect",
                Err(_) => "failed",
            },
        );
        result
    }
}
