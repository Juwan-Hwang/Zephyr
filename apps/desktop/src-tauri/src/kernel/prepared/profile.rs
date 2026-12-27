//! Cold activation is authorized by the stored profile and its resolved
//! release build. No webview field can nominate a binary, grant a provider
//! permission or replace another run. A journaled run uses startup recovery.
use super::{
    admission::HandoffResult, cold, handoff::ManagedPlan, managed, native, providers, AppHandle,
    Base, Delivery, Issue, PreparedChange, Previews, Uuid, NATIVE,
};
use crate::{
    core_manager::{
        core::{core_process, kernel_preference},
        resolve_app_paths, CoreStartResult,
    },
    kernel::state::{AcceptedText, ProfileSource},
    prism::{self, host::current_prism_input_generation},
    Settings, SettingsState,
};
use sha2::{Digest as _, Sha256};
use std::sync::Arc;
use tauri::Manager as _;
use zephyr_kernel::{Flavor, KernelKind};

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Remembered {
    group: Option<String>,
    node: String,
}

fn selections(settings: &Settings, profile: &str) -> Result<providers::Selections, Issue> {
    let Some(value) = settings.last_proxy_selection.get(profile) else {
        return Ok(providers::Selections::Profile(None));
    };
    let saved: Remembered = serde_json::from_str(value).map_err(|_| Issue::Selection)?;
    if saved
        .group
        .as_deref()
        .is_some_and(|name| name.trim().is_empty())
        || saved.node.trim().is_empty()
    {
        return Err(Issue::Selection);
    }
    Ok(providers::Selections::Profile(Some((
        saved.group,
        saved.node,
    ))))
}

// Until an offline Prism build is available, refuse a fresh base when the
// normal startup would add a patch, script or DNS overlay. Never silently
// start a reduced policy just because the controller is not running yet.
fn plain_profile(app: &AppHandle, profile: &str) -> Result<(), Issue> {
    let prism = app
        .try_state::<prism::PrismState>()
        .ok_or(Issue::Unavailable)?;
    let meta = prism::overrides::load_meta(&prism).map_err(|_| Issue::Read)?;
    if meta.items.iter().any(|item| {
        item.pending_removal
            || (item.enabled
                && (item.global || item.profile_ids.iter().any(|name| name == profile)))
    }) {
        return Err(Issue::RebuildProfile);
    }
    let path = prism::prism_data_dir(app).map_err(|_| Issue::Read)?;
    for entry in std::fs::read_dir(path).map_err(|_| Issue::Read)? {
        if entry
            .map_err(|_| Issue::Read)?
            .file_name()
            .to_string_lossy()
            .ends_with(".prism.yaml")
        {
            return Err(Issue::RebuildProfile);
        }
    }
    Ok(())
}

fn authorized(
    settings: &Settings,
    profile: &str,
    family: Option<KernelKind>,
) -> Result<(KernelKind, [u8; 32]), Issue> {
    let target = settings.kernel.for_profile(family);
    if target.flavor != Flavor::Release
        || target.kind == KernelKind::Mihomo
        || settings.dns_rewrite_enabled == Some(true)
        || !settings.custom_args.is_empty()
    {
        return Err(Issue::Selection);
    }
    let stamp = cold::host_revision(settings, profile, family, target.kind).ok_or(Issue::Stale)?;
    Ok((target.kind, stamp))
}

pub(super) fn confirm(app: &AppHandle, request: &managed::Request) -> Result<(), Issue> {
    let paths = resolve_app_paths(app).map_err(|_| Issue::Unavailable)?;
    let family = kernel_preference::family(&paths, &request.profile).map_err(|_| Issue::Read)?;
    let state = app.state::<SettingsState>();
    let settings = state.0.try_lock().map_err(|_| Issue::Busy)?;
    let (kind, stamp) = authorized(&settings, &request.profile, family)?;
    drop(settings);
    if request.target != kind
        || request.host_revision != Some(stamp)
        || request.sequence != current_prism_input_generation()
    {
        return Err(Issue::Stale);
    }
    Ok(())
}

fn prepare(
    app: &AppHandle,
    profile: String,
    base: Base,
    active: &dyn Fn() -> bool,
) -> Result<(managed::Request, Arc<AcceptedText>), Issue> {
    native::eligible(app)?;
    let sequence = current_prism_input_generation();
    let paths = resolve_app_paths(app).map_err(|_| Issue::Unavailable)?;
    let family = kernel_preference::family(&paths, &profile).map_err(|_| Issue::Read)?;
    let state = app.state::<SettingsState>();
    let settings = state.0.lock().map_err(|_| Issue::Unavailable)?;
    let (target, stamp) = authorized(&settings, &profile, family)?;
    let selections = selections(&settings, &profile)?;
    let prefs = settings.to_global_prefs();
    drop(settings);
    plain_profile(app, &profile)?;
    let (original, _file) =
        cold::read_profile(&paths.profiles_dir, &profile, active).map_err(|_| Issue::Read)?;
    let secret = core_process::generate_secret();
    let (effective, controller_port, _) =
        core_process::prepare_runtime_config(&original, &secret, Some(&prefs))
            .ok_or(Issue::Read)?;
    let yaml = serde_yaml::from_str(&effective).map_err(|_| Issue::Read)?;
    let speed = crate::speed_test::managed_speed_test(&yaml).map(providers::Speed::from);
    let source: Arc<str> = Arc::from(effective);
    let source_revision = Sha256::digest(original.as_bytes()).into();
    let mut text = AcceptedText::new(Arc::clone(&source));
    text.profile = Some(Arc::new(ProfileSource {
        name: profile.clone(),
        original,
    }));
    let request = managed::Request {
        target,
        intent: managed::Intent::Activate,
        sequence,
        profile,
        source_revision,
        selection_revision: None,
        host_revision: Some(stamp),
        preference: None,
        input: Arc::new(providers::Input {
            source,
            controller_port,
            secret,
            speed,
            selections,
            launch: providers::Launch::default(),
            approved_native_revision: None,
        }),
        home: paths.core_dir,
        files: std::collections::BTreeSet::new(),
        private_urls: std::collections::BTreeSet::new(),
        build: None,
    };
    base.require(Base::read(app)?)?;
    confirm(app, &request)?;
    Ok((request, Arc::new(text)))
}

fn claim(
    app: &AppHandle,
    id: Uuid,
    text: Arc<AcceptedText>,
) -> Result<(ManagedPlan, cold::LaunchAccess), Issue> {
    let previews = app.state::<Previews>();
    let claim = previews.plans.claim(NATIVE, id.as_u128())?;
    let current = match &claim.candidate().delivery {
        Delivery::Managed { request, .. } | Delivery::Routed { request, .. } => Arc::clone(request),
        _ => return Err(Issue::Selection),
    };
    plain_profile(app, &current.profile)?;
    confirm(app, &current)?;
    let admission = PreparedChange::verify_claim(app, claim, Some(&current), false)
        .map_err(|_| Issue::Check)?;
    let plan =
        ManagedPlan::prepare(app, id, admission, Some(text), false).map_err(|_| Issue::Check)?;
    let access = plan.access(app)?;
    Ok((plan, access))
}

pub(crate) async fn launch(
    app: AppHandle,
    profile: String,
    stop: u64,
) -> Result<CoreStartResult, String> {
    start(app, profile, stop)
        .await
        .map_err(|_| "KERNEL_PROFILE_ACTIVATION_FAILED".to_owned())
}

pub(super) async fn start(
    app: AppHandle,
    profile: String,
    stop: u64,
) -> Result<CoreStartResult, Issue> {
    let base = Base::read(&app)?;
    if base.run.is_some() || base.stop_epoch != stop || !native::startup::can_enter(&app) {
        return Err(Issue::Stale);
    }
    let operation = managed::Operation::begin(&app, None)?;
    base.require(operation.base)?;
    let active = operation.work.observer();
    let handle = app.clone();
    let (request, text) = super::worker(move || prepare(&handle, profile, base, &active)).await?;
    let ready = operation
        .prepare(request, None)
        .await
        .map_err(|_| Issue::Check)?;
    let id = Uuid::parse_str(&ready.plan_id).map_err(|_| Issue::Stale)?;
    let host = app.clone();
    let (plan, access) = super::worker(move || claim(&host, id, text)).await?;
    let outcome =
        super::worker(move || plan.run(&app, access).map_err(|_| Issue::Recovery)).await?;
    let HandoffResult::Observing { run } = outcome else {
        return Err(Issue::Recovery);
    };
    Ok(CoreStartResult {
        run: Some(run),
        managed: true,
        ..CoreStartResult::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use zephyr_kernel::KernelSelection;

    #[test]
    fn node_only_memory_accepts_null_or_absent_group_but_not_an_empty_label() {
        let mut settings = Settings::default();
        let name = "home.yaml";
        for raw in [r#"{"node":"a","group":null}"#, r#"{"node":"a"}"#] {
            settings
                .last_proxy_selection
                .insert(name.to_owned(), raw.to_owned());
            assert!(
                matches!(selections(&settings, name), Ok(providers::Selections::Profile(Some((None, node)))) if node == "a")
            );
        }
        for raw in [r#"{"node":"a","group":" "}"#, r#"{"group":null,"node":""}"#] {
            settings
                .last_proxy_selection
                .insert(name.to_owned(), raw.to_owned());
            assert!(selections(&settings, name).is_err());
        }
    }

    #[test]
    fn cold_activation_is_scoped_to_the_stored_profile_and_resolved_family() {
        let profile = "work.yaml";
        let mut settings = Settings {
            last_config: Some(profile.to_owned()),
            kernel: KernelSelection {
                kind: KernelKind::SingBox,
                flavor: Flavor::Release,
            },
            ..Settings::default()
        };
        assert!(authorized(&settings, "other.yaml", None).is_err());
        assert!(authorized(&settings, profile, Some(KernelKind::Mihomo)).is_err());
        assert_eq!(
            authorized(&settings, profile, None).unwrap().0,
            KernelKind::SingBox
        );
        let selected = Some(KernelKind::Xray);
        let (kind, before) = authorized(&settings, profile, selected).unwrap();
        assert_eq!(kind, KernelKind::Xray);
        settings.kernel = KernelSelection::MIHOMO;
        assert_eq!(authorized(&settings, profile, selected).unwrap().1, before);
        settings
            .last_proxy_selection
            .insert(profile.to_owned(), "legacy".to_owned());
        assert!(selections(&settings, profile).is_err());
        settings.last_proxy_selection.insert(
            profile.to_owned(),
            r#"{"group":"Pick","node":"node"}"#.to_owned(),
        );
        assert!(matches!(
            selections(&settings, profile),
            Ok(providers::Selections::Profile(Some(_)))
        ));
        assert_ne!(authorized(&settings, profile, selected).unwrap().1, before);
        settings.dns_rewrite_enabled = Some(true);
        assert!(authorized(&settings, profile, selected).is_err());
    }
}
