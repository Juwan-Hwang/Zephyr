//! Backend-owned preflight. Neither a selected file nor a successful check
//! commits an intent, writes a profile or changes a running session.
pub mod admission;
pub(crate) mod catalog;
pub(crate) mod check;
#[cfg(any(target_os = "linux", windows, target_os = "macos"))]
mod cold;
#[cfg(target_os = "linux")]
mod comparison;
pub(crate) mod diagnostics;
#[cfg(any(target_os = "linux", windows, target_os = "macos"))]
pub mod handoff;
pub mod managed;
pub mod native;
mod previous;
#[cfg(any(target_os = "linux", windows, target_os = "macos"))]
pub(crate) mod profile;
#[cfg(any(target_os = "linux", windows, target_os = "macos"))]
pub(crate) mod refresh;
#[cfg(target_os = "linux")]
mod reselect;
#[cfg(any(target_os = "linux", windows, target_os = "macos"))]
mod switch;
#[cfg(any(target_os = "linux", windows, target_os = "macos"))]
mod undo;
use super::{install, providers, state::RunRef};
use crate::core_manager::{CoreData, CoreState};
use serde::Serialize;
use std::{path::PathBuf, sync::Arc, time::Instant};
use tauri::{AppHandle, Manager as _};
use tauri_plugin_dialog::{DialogExt as _, MessageDialogButtons};
use uuid::Uuid;
use zephyr_kernel::{KernelKind, NativeEffects, NativeIssue};
use zephyr_kernel_install::{
    plans::{Claim, PlanError, Plans, Work, PLAN_TTL},
    AttachmentError, CheckedConfig, NativeAttachment, NativeSource, ProviderFile, VerifiedBuild,
};

const NATIVE: KernelKind = KernelKind::SingBox;

fn supports_unprivileged_policy(settings: &crate::Settings) -> bool {
    settings.tun_enabled != Some(true) && !settings.requires_system_guard()
}

#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Issue {
    Cancelled,
    Busy,
    Unavailable,
    Stale,
    Privilege,
    Selection,
    Read,
    Document(NativeIssue),
    MissingBuild,
    Build,
    Probe,
    Check,
    CheckOnly,
    Expired,
    Unconfirmed,
    RebuildProfile,
    Occupied,
    Recovery,
}

impl From<AttachmentError> for Issue {
    fn from(error: AttachmentError) -> Self {
        match error {
            AttachmentError::Privilege => Self::Privilege,
            AttachmentError::Selection => Self::Selection,
            AttachmentError::Read => Self::Read,
            AttachmentError::Document(issue) => Self::Document(issue),
            AttachmentError::Probe => Self::Probe,
            AttachmentError::Check => Self::Check,
        }
    }
}

impl From<PlanError> for Issue {
    fn from(error: PlanError) -> Self {
        match error {
            PlanError::Superseded => Self::Stale,
            PlanError::Expired => Self::Expired,
            PlanError::Busy => Self::Busy,
            PlanError::Unavailable => Self::Unavailable,
        }
    }
}

// Include the stopped revision. Two idle states separated by a start and a
// stop have different owners even though neither has an applied RunRef.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
struct Base {
    instance: u64,
    stop_epoch: u64,
    network: u64,
    run: Option<RunRef>,
}

impl Base {
    fn capture(core: &CoreData) -> Result<Self, Issue> {
        use crate::core_manager::core::core_process::{user_stop_count, user_stopped_since};
        let stop_epoch = user_stop_count();
        if user_stopped_since(stop_epoch) {
            return Err(Issue::Cancelled);
        }
        if core.runtime_reload_unconfirmed()
            || core.started_at().is_some() != core.run_ref().is_some()
        {
            return Err(Issue::Unconfirmed);
        }
        Ok(Self {
            instance: core.instance_revision(),
            stop_epoch,
            network: super::supervisor::network::awake_revision().ok_or(Issue::Stale)?,
            run: core.run_ref(),
        })
    }

    fn read(app: &AppHandle) -> Result<Self, Issue> {
        let state = app.state::<CoreState>();
        let core = state.0.lock().map_err(|_error| Issue::Unavailable)?;
        let result = Self::capture(&core);
        drop(core);
        result
    }

    fn require(self, current: Self) -> Result<(), Issue> {
        if self != current {
            return Err(Issue::Stale);
        }
        Ok(())
    }
}

struct NativeDraft {
    source: NativeAttachment,
    base: Base,
}

/// Neither the source nor the delivery receipt can be manufactured by IPC.
pub struct PreparedChange {
    base: Base,
    delivery: Delivery,
}

pub enum Delivery {
    /// The exact original bytes and selected files. Ordinary process only.
    Native {
        source: NativeAttachment,
        checked: Box<CheckedConfig>,
    },
    #[cfg(target_os = "linux")]
    Reselect(Box<reselect::Plan>),
    #[cfg(target_os = "linux")]
    Routed {
        request: Arc<managed::Request>,
        candidate: Box<super::supervisor::routed::Candidate>,
    },
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    Bundled {
        request: Arc<managed::Request>,
        text: Arc<crate::kernel::state::AcceptedText>,
        checked: Box<zephyr_kernel_install::recovery::BundledCheck>,
        dependencies: std::collections::BTreeMap<String, [u8; 32]>,
    },
    Managed {
        request: Arc<managed::Request>,
        decision: providers::Decision,
    },
}

#[derive(Default)]
pub(crate) struct Previews {
    pub(crate) catalog: catalog::Cache,
    history: diagnostics::History,
    plans: Arc<Plans<PreparedChange, NativeDraft>>,
    picker: Arc<tokio::sync::Mutex<()>>,
    dependencies: providers::Store,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Preview {
    operation_id: String,
    effects: NativeEffects,
    expires_in_seconds: u64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Ready {
    plan_id: String,
    kind: KernelKind,
    version: String,
    expires_in_seconds: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    managed: Option<managed::Review>,
}

impl Ready {
    fn new(
        id: Uuid,
        identity: &zephyr_kernel::BuildIdentity,
        managed: Option<managed::Review>,
    ) -> Self {
        Self {
            plan_id: id.to_string(),
            kind: identity.kind,
            version: identity.version.raw.clone(),
            expires_in_seconds: PLAN_TTL.as_secs(),
            managed,
        }
    }
}

/// The candidate stays private and cancellable during authorization and disk
/// checks. Only the final lifecycle owner can consume it for delivery.
pub struct Admission {
    claim: Claim<PreparedChange, NativeDraft>,
    files: Vec<ProviderFile>,
}

impl PreparedChange {
    pub fn cancel(app: &AppHandle, id: Uuid) -> Result<bool, Issue> {
        Ok(app.state::<Previews>().plans.cancel(NATIVE, id.as_u128())?)
    }

    fn require(&self, base: Base, current: Option<&managed::Request>) -> Result<(), Issue> {
        self.base.require(base)?;
        match (&self.delivery, current) {
            (Delivery::Native { .. }, None) => Ok(()),
            #[cfg(target_os = "linux")]
            (Delivery::Reselect(_), None) => Ok(()),
            (Delivery::Managed { request, .. }, Some(intent)) => request.require(intent),
            #[cfg(target_os = "linux")]
            (Delivery::Routed { request, .. }, Some(intent)) => request.require(intent),
            #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
            (Delivery::Bundled { request, .. }, Some(intent)) => request.require(intent),
            _ => Err(Issue::Stale),
        }
    }

    /// Blocking file checks stay outside lifecycle locks. No downloads or
    /// new grants are allowed. The plan ID binds stale consent to this review.
    pub fn verify(
        app: &AppHandle,
        id: Uuid,
        current: Option<&managed::Request>,
        accepted_stale: bool,
    ) -> Result<Admission, managed::Error> {
        let claim = app
            .state::<Previews>()
            .plans
            .claim(NATIVE, id.as_u128())
            .map_err(Issue::from)?;
        Self::verify_claim(app, claim, current, accepted_stale)
    }

    fn verify_claim(
        app: &AppHandle,
        claim: Claim<Self, NativeDraft>,
        current: Option<&managed::Request>,
        accepted_stale: bool,
    ) -> Result<Admission, managed::Error> {
        let change = claim.candidate();
        change.require(Base::read(app)?, current)?;
        let mut files = Vec::new();
        let receipt = match &change.delivery {
            Delivery::Native { checked, .. } => Some(checked.as_ref()),
            #[cfg(target_os = "linux")]
            Delivery::Routed { candidate, .. } => Some(candidate.receipt()),
            #[cfg(target_os = "linux")]
            Delivery::Reselect(selection) => Some(selection.candidate.receipt()),
            #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
            Delivery::Bundled { .. } => None,
            Delivery::Managed { request, decision } => {
                files = decision
                    .verify_files(&request.home, &request.files, &|| claim.check().is_ok())?;
                match decision {
                    providers::Decision::CheckPassed(candidate) => {
                        Some(candidate.checked(accepted_stale)?)
                    }
                    providers::Decision::Retain(_) => None,
                }
            }
        };
        claim.check().map_err(Issue::from)?;
        if let Some(checked) = receipt {
            checked.verify().map_err(|_e| Issue::Check)?;
        }
        if let Delivery::Managed { request, .. } = &change.delivery {
            for file in &files {
                file.revalidate(&request.home, &|| claim.check().is_ok())
                    .map_err(|_e| Issue::Stale)?;
            }
        }
        claim.check().map_err(Issue::from)?;
        Ok(Admission { claim, files })
    }
}

impl Admission {
    /// Call under lifecycle ownership with a fresh snapshot and observation.
    /// Neither the verification worker nor a stale preview can publish a run.
    fn admit_locked(
        self,
        app: &AppHandle,
        current: Option<&managed::Request>,
        observed: Option<&providers::Running>,
    ) -> Result<Delivery, managed::Error> {
        let change = self.claim.candidate();
        // This path can only publish metadata. Checked deliveries require
        // a durable reservation before the right to admit is consumed.
        let Delivery::Managed {
            request,
            decision: providers::Decision::Retain(keep),
        } = &change.delivery
        else {
            return Err(Issue::CheckOnly.into());
        };
        change.require(Base::read(app)?, current)?;
        let running = observed
            .filter(|run| Some(run.run) == change.base.run)
            .ok_or(Issue::Stale)?;
        keep.revalidate(running)?;
        self.claim.check().map_err(Issue::from)?;
        ProviderFile::confirm_batch(&self.files, &request.home).map_err(|_e| Issue::Stale)?;
        Ok(self.claim.admit().map_err(Issue::from)?.delivery)
    }
}

impl Previews {
    fn expire(&self, target: KernelKind, id: u128, deadline: Instant) {
        let weak = Arc::downgrade(&self.plans);
        tauri::async_runtime::spawn(async move {
            tokio::time::sleep_until(deadline.into()).await;
            // Expiry may delete files. A sleeping timer must not keep the
            // entire app, an installation lease or the candidate table alive.
            let _result = tokio::task::spawn_blocking(move || {
                weak.upgrade()
                    .map(|plans| plans.expire(target, id, Instant::now()))
            })
            .await;
        });
    }
}

fn pick(
    app: &AppHandle,
    active: &dyn Fn() -> bool,
) -> Result<(NativeAttachment, NativeEffects), Issue> {
    if !active() {
        return Err(Issue::Cancelled);
    }
    let document = app
        .dialog()
        .file()
        .set_title(format!("{} · JSON / JSONC", NATIVE.id()))
        .add_filter("JSON / JSONC", &["json", "jsonc"])
        .blocking_pick_file()
        .ok_or(Issue::Cancelled)?;
    if !active() {
        return Err(Issue::Cancelled);
    }
    let selected = NativeSource::select(document.as_path().ok_or(Issue::Selection)?)?;
    let count = selected.dependency_count();
    if !active() {
        return Err(Issue::Cancelled);
    }
    let files = if count == 0 {
        Vec::new()
    } else {
        app.dialog()
            .file()
            .set_title(format!("{} · Local rule sets ({count})", NATIVE.id()))
            .add_filter("SRS / JSON", &["srs", "json"])
            .blocking_pick_files()
            .ok_or(Issue::Cancelled)?
            .into_iter()
            .map(|file| file.as_path().map(PathBuf::from).ok_or(Issue::Selection))
            .collect::<Result<Vec<_>, _>>()?
    };
    if !active() {
        return Err(Issue::Cancelled);
    }
    selected.attach(&files).map_err(Into::into)
}

fn notice(effects: &NativeEffects) -> String {
    let addresses = effects
        .listeners
        .iter()
        .take(8)
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(", ");
    let api = if effects.private_controller {
        "yes"
    } else {
        "no"
    };
    format!("Allow a local {} check of the selected files? Only approve files you trust.

Loopback listeners ({} total, up to 8 shown) {addresses}
Private controller {api}
Local rule sets {}

The original configuration can access the network. No elevation, managed TUN or automatic system proxy changes. Checking does not activate it.", NATIVE.id(), effects.listeners.len(), effects.local_rule_sets)
}

fn choose(
    app: &AppHandle,
    active: &dyn Fn() -> bool,
) -> Result<(NativeAttachment, NativeEffects), Issue> {
    let (source, effects) = pick(app, active)?;
    if !active() {
        return Err(Issue::Cancelled);
    }
    // A WebView command alone cannot authorize checking an arbitrary file.
    let consent = app
        .dialog()
        .message(notice(&effects))
        .title(format!("Zephyr · {}", NATIVE.id()))
        .buttons(MessageDialogButtons::OkCancel)
        .blocking_show();
    if !consent || !active() {
        return Err(Issue::Cancelled);
    }
    Ok((source, effects))
}

fn check(
    app: &AppHandle,
    draft: NativeDraft,
    active: &dyn Fn() -> bool,
) -> Result<(NativeDraft, CheckedConfig), Issue> {
    if !active() {
        return Err(Issue::Cancelled);
    }
    draft.base.require(Base::read(app)?)?;
    let directory = install::root(app).map_err(|_error| Issue::Unavailable)?;
    let build = VerifiedBuild::lookup(&directory, NATIVE)
        .map_err(|_error| Issue::Build)?
        .ok_or(Issue::MissingBuild)?;
    if !active() {
        return Err(Issue::Cancelled);
    }
    let checked = draft.source.check(build, active).map_err(|error| {
        if active() {
            Issue::from(error)
        } else {
            Issue::Cancelled
        }
    })?;
    Ok((draft, checked))
}

async fn worker<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, Issue> + Send + 'static,
) -> Result<T, Issue> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|_error| Issue::Unavailable)?
}

#[tauri::command]
pub(crate) async fn preview_native_kernel(
    window: tauri::WebviewWindow,
    app: AppHandle,
) -> Result<Preview, Issue> {
    require_main(&window)?;
    let store = app.state::<Previews>();
    let picker = Arc::clone(&store.picker)
        .try_lock_owned()
        .map_err(|_error| Issue::Busy)?;
    let base = Base::read(&app)?;
    let id = Uuid::new_v4();
    // Reserve synchronously. A delayed worker only observes this ticket.
    // Dropping the async call revokes it even if a dialog is already open.
    let operation = store.plans.begin_preview(NATIVE, id.as_u128())?;
    let active = operation.observer();
    let handle = app.clone();
    let (source, effects) = worker(move || {
        let selected = choose(&handle, &active);
        drop(picker);
        selected
    })
    .await?;
    base.require(Base::read(&app)?)?;
    let deadline = operation.preview(NativeDraft { source, base })?;
    store.expire(NATIVE, id.as_u128(), deadline);
    Ok(Preview {
        operation_id: id.to_string(),
        effects,
        expires_in_seconds: PLAN_TTL.as_secs(),
    })
}

#[tauri::command]
pub(crate) async fn preflight_native_kernel(
    window: tauri::WebviewWindow,
    app: AppHandle,
    operation_id: String,
) -> Result<Ready, Issue> {
    require_main(&window)?;
    let id = Uuid::parse_str(&operation_id).map_err(|_error| Issue::Stale)?;
    let store = app.state::<Previews>();
    let plan_id = Uuid::new_v4();
    let trace = diagnostics::Trace::begin(&app, plan_id, Some(NATIVE));
    let result = preflight_native(&app, &store, id, plan_id).await;
    trace.prepared(&result);
    result
}

async fn preflight_native(
    app: &AppHandle,
    store: &Previews,
    id: Uuid,
    plan_id: Uuid,
) -> Result<Ready, Issue> {
    let (operation, approved) =
        store
            .plans
            .approve_work(NATIVE, id.as_u128(), plan_id.as_u128())?;
    let active = operation.observer();
    let handle = app.clone();
    let (draft, checked) = worker(move || check(&handle, approved, &active)).await?;
    draft.base.require(Base::read(app)?)?;
    let summary = Ready::new(plan_id, checked.identity(), None);
    let deadline = operation.publish(PreparedChange {
        base: draft.base,
        delivery: Delivery::Native {
            source: draft.source,
            checked: Box::new(checked),
        },
    })?;
    store.expire(NATIVE, plan_id.as_u128(), deadline);
    Ok(summary)
}

pub(super) fn require_main(window: &tauri::WebviewWindow) -> Result<(), Issue> {
    let url = window.url().map_err(|_url| Issue::Privilege)?;
    if super::commands::main_document(window.label(), &url) {
        Ok(())
    } else {
        Err(Issue::Privilege)
    }
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum RefreshRequest {
    Status,
    Apply(u64),
    Defer(u64),
}

#[derive(Serialize)]
pub(crate) struct RefreshStatus {
    operation: u64,
    seconds: u64,
    deferred: bool,
    warned: bool,
}

#[tauri::command]
pub(crate) async fn kernel_refresh(
    app: AppHandle,
    window: tauri::WebviewWindow,
    run: super::commands::ExpectedRun,
    request: RefreshRequest,
) -> Result<Option<RefreshStatus>, Issue> {
    require_main(&window)?;
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    {
        refresh::control(app, &run, request).await
    }
    #[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
    {
        let _ = (app, run, request);
        Err(Issue::Unavailable)
    }
}

#[tauri::command]
pub(crate) async fn probe_kernel(
    app: AppHandle,
    window: tauri::WebviewWindow,
    plan_id: String,
    node: usize,
) -> Result<zephyr_kernel::comparison::Report, Issue> {
    require_main(&window)?;
    native::startup::require_outbound(&app)
        .await
        .map_err(|_guard| Issue::Unconfirmed)?;
    #[cfg(target_os = "linux")]
    {
        comparison::probe(
            app,
            Uuid::parse_str(&plan_id).map_err(|_id| Issue::Stale)?,
            node,
        )
        .await
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (app, plan_id, node);
        Err(Issue::Unavailable)
    }
}

#[tauri::command]
pub(crate) async fn switch_kernel(
    app: AppHandle,
    window: tauri::WebviewWindow,
    plan_id: String,
) -> Result<admission::HandoffResult, native::ActivationFailure> {
    require_main(&window).map_err(|issue| native::ActivationFailure::Blocked {
        reason: issue.into(),
    })?;
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    {
        native::activate(app, &plan_id, switch::Switch::prompt, switch::Switch::run).await
    }
    #[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
    {
        let _ = (app, plan_id);
        Err(native::ActivationFailure::Blocked {
            reason: check::Blocked::UnsupportedTarget,
        })
    }
}

#[tauri::command]
pub(crate) async fn activate_kernel_profile(
    app: AppHandle,
    window: tauri::WebviewWindow,
    profile: String,
    kind: KernelKind,
    run: crate::kernel::commands::ExpectedRun,
    on_started: tauri::ipc::Channel<String>,
) -> Result<admission::HandoffResult, native::ActivationFailure> {
    require_main(&window).map_err(|issue| native::ActivationFailure::Blocked {
        reason: issue.into(),
    })?;
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    {
        profile::activate(app, profile, &run, kind, on_started).await
    }
    #[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
    {
        let _ = (app, profile, kind, run, on_started);
        Err(native::ActivationFailure::Blocked {
            reason: check::Blocked::UnsupportedTarget,
        })
    }
}

#[tauri::command]
pub(crate) async fn switch_bundled_tun(
    app: AppHandle,
    window: tauri::WebviewWindow,
    run: super::commands::ExpectedRun,
    enable: bool,
    on_started: tauri::ipc::Channel<String>,
) -> Result<admission::HandoffResult, native::ActivationFailure> {
    require_main(&window).map_err(|reason| native::ActivationFailure::Blocked {
        reason: reason.into(),
    })?;
    #[cfg(any(windows, target_os = "macos"))]
    {
        profile::device::switch(app, &run, enable, on_started).await
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let _ = (app, run, enable, on_started);
        Err(native::ActivationFailure::Blocked {
            reason: check::Blocked::UnsupportedTarget,
        })
    }
}

#[tauri::command]
pub(crate) async fn undo_kernel_switch(
    app: AppHandle,
    window: tauri::WebviewWindow,
    run: crate::kernel::commands::ExpectedRun,
) -> Result<RunRef, native::ActivationFailure> {
    let blocked = |reason: Issue| native::ActivationFailure::Blocked {
        reason: reason.into(),
    };
    require_main(&window).map_err(blocked)?;
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    {
        let handle = app.clone();
        let plan = worker(move || undo::Undo::prompt(&handle, &run))
            .await
            .map_err(blocked)?;
        tokio::task::spawn_blocking(move || plan.run(&app))
            .await
            .map_err(|_worker| native::ActivationFailure::Frozen)?
            .map_err(Into::into)
    }
    #[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
    {
        let _ = (app, run);
        Err(native::ActivationFailure::Blocked {
            reason: check::Blocked::UnsupportedTarget,
        })
    }
}

#[tauri::command]
pub(crate) async fn cancel_kernel_preflight(app: AppHandle, id: String) -> Result<bool, Issue> {
    let token = Uuid::parse_str(&id).map_err(|_error| Issue::Stale)?;
    worker(move || {
        let cancelled = PreparedChange::cancel(&app, token)?;
        if cancelled {
            diagnostics::Trace::resume(&app, token).blocked(&Issue::Cancelled);
        }
        Ok(cancelled)
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stops_reloads_and_unconfirmed_transitions_invalidate_preview() -> Result<(), Issue> {
        let mut core = CoreData::new();
        let stopped = Base::capture(&core)?;
        core.set_started_at(Some(Instant::now()));
        assert_eq!(Base::capture(&core), Err(Issue::Unconfirmed));
        core.set_confirmed_runtime_config(Some(String::new()));
        let prior = Base::capture(&core)?;
        core.set_confirmed_runtime_config(Some(String::new()));
        assert_eq!(prior.require(Base::capture(&core)?), Err(Issue::Stale));
        core.mark_runtime_reload_unconfirmed();
        assert_eq!(Base::capture(&core), Err(Issue::Unconfirmed));
        core.set_started_at(None);
        assert_eq!(stopped.require(Base::capture(&core)?), Err(Issue::Stale));
        Ok(())
    }

    #[test]
    fn user_notice_and_preview_omit_source_and_control_data(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let bytes = br#"{"experimental":{"clash_api":{"external_controller":"127.0.0.1:14567","secret":"private-token"}},"route":{"rule_set":[{"type":"local","path":"private-file.srs"}]}}"#;
        let (effects, _) = zephyr_kernel::NativeConfig::inspect(bytes)
            .map_err(|_error| "fixture")?
            .into_selection();
        let message = notice(&effects);
        let payload = serde_json::to_string(&Preview {
            operation_id: Uuid::new_v4().to_string(),
            effects,
            expires_in_seconds: PLAN_TTL.as_secs(),
        })?;
        for text in [message, payload] {
            assert!(!text.contains("14567"));
            assert!(!text.contains("private-"));
        }
        Ok(())
    }
}
