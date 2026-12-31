//! A device transition is not a kernel preference or a profile activation.
//! Keep both independent launch checks tied to the observed foreground run.
use super::{
    cold, core_process, current_prism_input_generation, kernel_preference, managed, native,
    resolve_app_paths, AppHandle, Base, BundledPlan, BundledRequest, Candidate, HandoffResult,
    Issue, KernelKind, Previews, ProcessOwner, SettingsState, Trace,
};
use crate::kernel::{
    commands::ExpectedRun,
    prepared::{admission, install, previous::Origin, worker, Ready},
    providers::recovery::Binding,
    supervisor::network,
};
use native::ActivationFailure;
use std::sync::Arc;
use tauri::Manager as _;
use tauri_plugin_dialog::{DialogExt as _, MessageDialogButtons};
use zephyr_kernel_install::recovery::SealedSnapshot;

pub(super) fn confirm(app: &AppHandle, edit: &Binding, generation: u64) -> Result<(), Issue> {
    let paths = resolve_app_paths(app).map_err(|_paths| Issue::Unavailable)?;
    let choice =
        kernel_preference::canonical_family(&paths, &edit.profile).map_err(|_meta| Issue::Read)?;
    let state = app.state::<SettingsState>();
    let settings = state.0.try_lock().map_err(|_lock| Issue::Busy)?;
    let projected = cold::device::project(&settings, &edit.profile, choice, edit.elevated);
    drop(settings);
    if generation != current_prism_input_generation()
        || projected.is_none()
        || projected != edit.device.zip(edit.host_revision)
    {
        return Err(Issue::Stale);
    }
    Ok(())
}

struct Checked {
    plan: BundledPlan,
    origin: Origin,
    sealed: SealedSnapshot,
}

impl Checked {
    fn prepare(
        app: &AppHandle,
        operation: managed::Operation,
        enable: bool,
    ) -> Result<Self, Issue> {
        let base = operation.base;
        if !native::startup::can_enter(app) || admission::bundled_source(app)? == enable {
            return Err(Issue::Unconfirmed);
        }
        base.require(Base::read(app)?)?;
        let generation = current_prism_input_generation();
        let ticket = operation.work.claim_inline()?;
        let active = || {
            ticket.check().is_ok()
                && !core_process::user_stopped_since(base.stop_epoch)
                && network::awake_at(base.network)
                && current_prism_input_generation() == generation
        };
        let home = install::root(app).map_err(|_root| Issue::Unavailable)?;
        let key =
            crate::core_manager::core::crypto::kernel_snapshot_key().ok_or(Issue::Recovery)?;
        let (origin, sealed) = Origin::prepare(app, base, &home, &key)?;
        let observation = origin.bundled()?;
        if !active() || observation.verified().hosted() == enable {
            return Err(Issue::Stale);
        }
        let paths = resolve_app_paths(app).map_err(|_paths| Issue::Unavailable)?;
        let state = app.state::<SettingsState>();
        let name = state
            .0
            .try_lock()
            .map_err(|_lock| Issue::Busy)?
            .last_config
            .clone()
            .ok_or(Issue::RebuildProfile)?;
        let choice =
            kernel_preference::canonical_family(&paths, &name).map_err(|_meta| Issue::Read)?;
        let (device, host) = {
            let settings = state.0.try_lock().map_err(|_lock| Issue::Busy)?;
            cold::device::project(&settings, &name, choice, enable).ok_or(Issue::Privilege)?
        };
        let owner = ProcessOwner {
            operation: operation.plan.as_u64_pair().0,
            ..ProcessOwner::primary(base.instance.checked_add(2).ok_or(Issue::Stale)?)
        };
        let (activation, target) = observation
            .prepare_device(&home, owner, device, host, &active)
            .map_err(|_error| Issue::Check)?;
        if activation.profile != name || activation.elevated != enable {
            return Err(Issue::Stale);
        }
        let profile_file = cold::source(
            &paths.profiles_dir,
            &name,
            activation.source_revision,
            &active,
        )
        .map_err(|_file| Issue::RebuildProfile)?;
        let snapshot = target.snapshot();
        let candidate = Candidate::prepare_with_target(
            owner,
            target.binding(),
            target,
            snapshot,
            |_, receipt, id| receipt.seal(&key, id),
        )
        .map_err(|_check| Issue::Check)?;
        let plan = BundledPlan {
            activation,
            ticket,
            base,
            request: BundledRequest::Device { generation },
            profile_file,
            profiles_dir: paths.profiles_dir,
            candidate,
        };
        Ok(Self {
            plan,
            origin,
            sealed: sealed.ok_or(Issue::Recovery)?,
        })
    }

    fn current(&self, app: &AppHandle) -> Result<(), Issue> {
        let plan = &self.plan;
        plan.ticket.check()?;
        plan.base.require(Base::read(app)?)?;
        if admission::bundled_source(app)? == plan.activation.elevated {
            return Err(Issue::Stale);
        }
        plan.profile_file
            .revalidate(&plan.profiles_dir, &|| plan.ticket.check().is_ok())
            .map_err(|_changed| Issue::Stale)?;
        plan.request.confirm(app, &plan.activation)
    }

    fn prompt(&self, app: &AppHandle) -> Result<(), Issue> {
        self.current(app)?;
        let dialog = Arc::clone(&app.state::<Previews>().picker)
            .try_lock_owned()
            .map_err(|_busy| Issue::Busy)?;
        let host = super::HOST_NAME;
        let action = if self.plan.activation.elevated {
            format!("Allow the {host} to run the bundled mihomo build as administrator and save TUN as enabled? It will take over IPv4, IPv6 and DNS routes for this device. An ordinary desktop restart does not grant service access.")
        } else {
            format!("Stop the {host} tunnel, run bundled mihomo without elevation and save TUN as disabled? IPv4, IPv6 and DNS may go directly to the network. Recovery may restart the previous privileged tunnel.")
        };
        let accepted = app.dialog().message(format!("{action}\n\nSwitching interrupts connections. Traffic may bypass the tunnel while it is disconnected. Zephyr will keep an encrypted recovery copy and try to restore the previous process if startup fails."))
            .title("Zephyr: TUN")
            .buttons(MessageDialogButtons::OkCancel).blocking_show();
        drop(dialog);
        if !accepted {
            return Err(Issue::Cancelled);
        }
        #[cfg(target_os = "macos")]
        if self.plan.activation.elevated {
            self.current(app)?;
            admission::authorize_host()?;
        }
        self.current(app)
    }
}

pub(in crate::kernel::prepared) async fn switch(
    app: AppHandle,
    run: &ExpectedRun,
    enable: bool,
    started: tauri::ipc::Channel<String>,
) -> Result<HandoffResult, ActivationFailure> {
    let blocked = |reason: Issue| ActivationFailure::Blocked {
        reason: reason.into(),
    };
    let operation = managed::Operation::begin(&app, Some(run)).map_err(blocked)?;
    started
        .send(operation.ticket().to_string())
        .map_err(|_gone| blocked(Issue::Cancelled))?;
    let id = operation.plan;
    let trace = Trace::begin(&app, id, Some(KernelKind::Mihomo));
    let preparation = trace.clone();
    let handle = app.clone();
    // A dismissed IPC caller cannot leave a dialog worker able to launch.
    let checked = worker(move || {
        let checked = Checked::prepare(&handle, operation, enable)?;
        preparation.ready(&Ready::new(id, &checked.plan.activation.build, None));
        checked.prompt(&handle)?;
        Ok(checked)
    })
    .await
    .inspect_err(|issue| trace.blocked(issue))
    .map_err(blocked)?;
    tokio::task::spawn_blocking(move || {
        trace.deliver(|| {
            checked
                .plan
                .run_with(&app, Some((checked.origin, checked.sealed)))
        })
    })
    .await
    .map_err(|_worker| ActivationFailure::Frozen)?
}
