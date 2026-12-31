//! Discovery is public metadata. Only the main application document may
//! retrieve the complete live session, including its controller credentials.
pub(crate) mod balancer;
use super::{state::RunRef, supervisor::native::NativeObservation};
use crate::core_manager::core::session::{ExtensionSession, Mode};
use crate::core_manager::{CoreData, CoreState};
use serde::Serialize;
use zephyr_kernel::{Kernel, KernelCaps, KernelKind, KernelSelection};

/// A webview can name a previously published run, never create one. Do not
/// intern the session supplied over IPC into a process-local `RunRef`.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ExpectedRun {
    session: String,
    instance: u64,
    apply: u64,
}

impl ExpectedRun {
    pub(crate) fn matches(&self, run: RunRef) -> bool {
        self.session == run.session && self.instance == run.instance && self.apply == run.apply
    }

    pub(crate) fn bundled(&self, core: &CoreData) -> Option<RunRef> {
        let run = core.run_ref()?;
        (core.kernel() == KernelKind::Mihomo
            && core.extension_session().is_none()
            && !core.runtime_reload_unconfirmed()
            && core.started_at().is_some()
            && core.instance_revision() == run.instance
            && self.matches(run))
        .then_some(run)
    }
}

/// Small enough to piggyback on the existing heartbeat. A missed event can
/// prompt a fresh authorized read, without polling credentials or profiles.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub(crate) enum SessionHint {
    Stopped,
    Unconfirmed,
    Active {
        run: RunRef,
    },
    #[cfg(any(test, target_os = "macos"))]
    Revoked {
        run: RunRef,
    },
}

impl SessionHint {
    #[cfg(any(test, target_os = "macos"))]
    fn after_receipt(
        core: &CoreData,
        run: RunRef,
        observed: Option<super::supervisor::OwnedPid>,
    ) -> Option<Self> {
        if core.run_ref() != Some(run)
            || core.process().is_some()
            || core.extension_session().is_some()
        {
            return None;
        }
        Some(
            if super::supervisor::receipt::confirms(core.privileged_owner(), observed)
                && !core.runtime_reload_unconfirmed()
                && core.started_at().is_some()
                && core.instance_revision() == run.instance
            {
                Self::Active { run }
            } else {
                Self::Revoked { run }
            },
        )
    }

    #[cfg(target_os = "macos")]
    pub(crate) async fn heartbeat(state: &CoreState) -> Option<Self> {
        use crate::core_manager::core::{tun_manager, CORE_START_LOCK};
        let run = {
            let _start = CORE_START_LOCK.try_lock().ok()?;
            let core = state.0.try_lock().ok()?;
            if core.process().is_some()
                || core.extension_session().is_some()
                || core.run_ref().is_none()
            {
                return Self::sample(&core);
            }
            core.run_ref()?
        };
        let observed = tun_manager::current_root().await;
        let _start = CORE_START_LOCK.try_lock().ok()?;
        let core = state.0.try_lock().ok()?;
        Self::after_receipt(&core, run, observed)
    }

    pub(crate) fn sample(core: &CoreData) -> Option<Self> {
        if core.runtime_reload_unconfirmed() {
            return Some(Self::Unconfirmed);
        }
        let Some(run) = core.run_ref() else {
            return Some(if core.started_at().is_none() && core.process().is_none() {
                Self::Stopped
            } else {
                Self::Unconfirmed
            });
        };
        if core.started_at().is_none() || core.instance_revision() != run.instance {
            return Some(Self::Unconfirmed);
        }
        let registered = match core.process() {
            Some(child) => child.primary_registered(run)?,
            // A childless process needs independent proof from its launch.
            None => false,
        };
        Some(if registered {
            Self::Active { run }
        } else {
            Self::Unconfirmed
        })
    }
}

/// A local handshake says nothing about external connectivity. A missing
/// receipt on an extension must never restore the default controller surface.
#[derive(Serialize, PartialEq, Eq, Debug)]
#[serde(tag = "level", rename_all = "snake_case")]
enum Evidence {
    Stopped,
    Unconfirmed,
    Applied,
    ProcessOnly,
    LocalHandshakes {
        count: usize,
    },
    ManagedReady,
    #[cfg(target_os = "linux")]
    RoutedReady,
}

impl From<NativeObservation> for Evidence {
    fn from(value: NativeObservation) -> Self {
        match value {
            NativeObservation::ProcessOnly => Self::ProcessOnly,
            NativeObservation::LocalHandshakes(count) => Self::LocalHandshakes { count },
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Family {
    kind: KernelKind,
    independent_default: bool,
    display_name: &'static str,
}

impl Family {
    fn describe(kind: KernelKind) -> Self {
        let display_name = match kind {
            KernelKind::Mihomo => Kernel::default().descriptor().display_name,
            KernelKind::SingBox => kind.id(),
            KernelKind::Xray => "Xray",
        };
        Self {
            kind,
            display_name,
            independent_default: independent_preference(kind),
        }
    }
}

/// Standalone writes cannot rely on a successful live handoff.
pub(crate) fn independent_preference(kind: KernelKind) -> bool {
    // Inventory also includes builds without a managed cold-start path.
    kind == KernelKind::Mihomo
        || (cfg!(any(target_os = "linux", windows, target_os = "macos"))
            && kind == KernelKind::SingBox)
}

/// The installer can understand additional builds before the desktop can
/// activate them. Preference IPC and its menu must use the same list.
#[cfg(target_os = "linux")]
pub(crate) const SELECTABLE: [KernelKind; 3] = KernelKind::ALL;
#[cfg(not(target_os = "linux"))]
pub(crate) const SELECTABLE: [KernelKind; 2] = [KernelKind::Mihomo, KernelKind::SingBox];

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum DisconnectProtection {
    Unsupported,
    System,
    Automatic,
    Disabled,
    RequiredUnavailable,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct KernelInfo {
    families: [Family; SELECTABLE.len()],
    /// Host lifecycle eligibility only. Each target still needs preflight.
    handoff_targets: Vec<KernelKind>,
    /// Loading a different profile never implies that the current one can
    /// be re-rendered for that target. Includes same-family activations.
    activation_targets: Vec<KernelKind>,
    /// Availability of a predecessor only. Undo always rechecks its policy.
    can_undo_switch: bool,
    kind: KernelKind,
    display_name: &'static str,
    default: KernelSelection,
    profile_override: Option<KernelKind>,
    profile_override_known: bool,
    run: Option<RunRef>,
    /// The bundled version is not proof of the installed version.
    version: Option<String>,
    /// None for native documents or an unconfirmed extension generation.
    caps: Option<KernelCaps>,
    evidence: Evidence,
    native: bool,
    federated: bool,
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    #[serde(skip_serializing_if = "Option::is_none")]
    node_assignments: Option<super::supervisor::federation::NodeAssignments>,
    /// Effective setting for future starts, independent of the current delivery.
    #[serde(skip_serializing_if = "Option::is_none")]
    node_federation: Option<bool>,
    disconnect_protection: Option<DisconnectProtection>,
    runtime_unconfirmed: bool,
    diagnostic_count: Option<usize>,
}

impl KernelInfo {
    pub(super) fn snapshot(core: &CoreData, default: KernelSelection) -> Self {
        #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
        let node_assignments = core
            .process()
            .and_then(super::supervisor::ManagedChild::node_assignments);
        let mut info = Self {
            families: SELECTABLE.map(Family::describe),
            handoff_targets: Vec::new(),
            activation_targets: Vec::new(),
            can_undo_switch: false,
            kind: core.kernel(),
            display_name: Family::describe(core.kernel()).display_name,
            default,
            profile_override: None,
            profile_override_known: false,
            run: core.run_ref(),
            version: None,
            caps: None,
            evidence: Evidence::Unconfirmed,
            native: false,
            node_federation: None,
            disconnect_protection: None,
            #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
            federated: node_assignments.is_some(),
            #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
            node_assignments,
            #[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
            federated: false,
            runtime_unconfirmed: true,
            diagnostic_count: None,
        };
        if let Some(session) = core.extension_session() {
            info.native = matches!(session.mode, Mode::Native { .. });
            if info.extension(core, session).is_none() {
                info.run = None;
            }
        } else if core.kernel() == KernelKind::Mihomo {
            info.caps = Some(zephyr_kernel::Mihomo::default().static_caps());
            info.runtime_unconfirmed = core.runtime_reload_unconfirmed()
                || core.started_at().is_some() != info.run.is_some();
            if info.runtime_unconfirmed {
                info.run = None;
            } else {
                info.evidence = if info.run.is_some() {
                    Evidence::Applied
                } else {
                    Evidence::Stopped
                };
                info.diagnostic_count =
                    core.applied().map(|config| config.report.diagnostics.len());
                #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
                if info.run.is_some() && !info.federated && core.profile_input().is_some() {
                    info.handoff_targets = SELECTABLE.to_vec();
                    info.activation_targets.clone_from(&info.handoff_targets);
                }
            }
        }
        info
    }

    fn profile(&self, core: &CoreData) -> Option<String> {
        self.run?;
        match core.extension_session().map(|s| &s.mode) {
            #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
            Some(mode) => mode.binding().map(|binding| binding.profile.clone()),
            #[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
            Some(Mode::Native { .. }) => None,
            None => core.last_config_path().map(str::to_owned),
        }
    }

    // Metadata errors only affect attribution. Losing an encrypted profile's
    // sidecar must not tear down a confirmed transport or imply inheritance.
    async fn attribute(
        &mut self,
        app: tauri::AppHandle,
        active_profile: Option<String>,
        state: &CoreState,
    ) -> Result<(), &'static str> {
        let verified = if super::guard::armed() {
            matches!(
                tokio::task::spawn_blocking(super::guard::verify).await,
                Ok(Ok(()))
            )
        } else {
            false
        };
        {
            use tauri::Manager as _;
            let settings = app.state::<crate::SettingsState>();
            let guard = settings.0.try_lock().map_err(|_busy| "busy")?;
            self.disconnect_protection = Some(if verified {
                DisconnectProtection::System
            } else if guard.requires_system_guard() || super::guard::pending() {
                DisconnectProtection::RequiredUnavailable
            } else if guard.protect_during_disconnect == Some(false) {
                DisconnectProtection::Disabled
            } else if cfg!(any(windows, target_os = "macos", target_os = "linux")) {
                DisconnectProtection::Automatic
            } else {
                DisconnectProtection::Unsupported
            });
            #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
            {
                self.node_federation = Some(guard.federation_enabled());
            }
        }
        let Some(profile) = active_profile else {
            self.profile_override_known = !self.runtime_unconfirmed;
            return Ok(());
        };
        let result = tokio::task::spawn_blocking(move || {
            let paths =
                crate::core_manager::resolve_app_paths(&app).map_err(|_path| "unavailable")?;
            crate::core_manager::core::kernel_preference::family(&paths, &profile)
        })
        .await
        .unwrap_or(Err("unavailable"));
        let core = state.0.lock().map_err(|_lock| "unavailable")?;
        self.accept_override(&core, result)
    }

    fn accept_override(
        &mut self,
        core: &CoreData,
        result: Result<Option<KernelKind>, &'static str>,
    ) -> Result<(), &'static str> {
        if self.run != core.run_ref() || core.runtime_reload_unconfirmed() {
            return Err("busy");
        }
        self.profile_override_known = result.is_ok();
        self.profile_override = result.ok().flatten();
        Ok(())
    }

    fn extension(&mut self, core: &CoreData, session: &ExtensionSession) -> Option<()> {
        if core.runtime_reload_unconfirmed()
            || core.started_at().is_none()
            || session.owner.run.instance != core.instance_revision()
            || session.owner.run.durable().ok()? != session.snapshot.run
        {
            return None;
        }
        let child = core.process()?;
        match &session.mode {
            Mode::Native { evidence, .. } => {
                self.version = Some(child.native_version(session.owner)?);
                self.evidence = (*evidence).into();
            }
            #[cfg(target_os = "linux")]
            Mode::Routed { document, .. } => {
                if core.kernel() != KernelKind::Xray
                    || !child.routed_current(session.owner, document)
                {
                    return None;
                }
                self.version = Some(document.build().identity.version.raw.clone());
                self.caps = Some(document.static_caps());
                self.evidence = Evidence::RoutedReady;
            }
            #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
            Mode::Managed { audited, .. } => {
                if !child.managed_current(session.owner, audited) {
                    return None;
                }
                self.version = Some(audited.build().identity.version.raw.clone());
                self.caps = Some(audited.static_caps());
                self.diagnostic_count = Some(audited.report().diagnostics.len());
                self.evidence = Evidence::ManagedReady;
            }
        }
        self.runtime_unconfirmed = false;
        #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
        {
            self.can_undo_switch = session.has_live_fallback();
            if !self.native && !self.federated {
                self.handoff_targets = vec![KernelKind::Mihomo];
                self.activation_targets = SELECTABLE.to_vec();
            }
        }
        Some(())
    }
}

#[cfg(target_os = "linux")]
struct RoutedMenu(std::sync::Arc<zephyr_kernel::xray::render::Audited>);

#[cfg(target_os = "linux")]
impl Serialize for RoutedMenu {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.0.menu().serialize(serializer)
    }
}

/// IPC response only. Never log, persist, broadcast or derive Debug.
#[derive(Serialize)]
pub(crate) struct Session {
    info: KernelInfo,
    facts: zephyr_kernel::control::RuntimeFacts,
    controller: Option<Controller>,
    #[cfg(target_os = "linux")]
    #[serde(rename = "routedMenu", skip_serializing_if = "Option::is_none")]
    routed_menu: Option<RoutedMenu>,
    /// Profile metadata stays on the authorized IPC channel as well.
    #[serde(rename = "activeConfig")]
    active_config: Option<String>,
    /// Only ordinary deliveries track Zephyr's rewrite separately from the
    /// profile's own DNS. A restored snapshot must keep its accepted overlay.
    #[serde(rename = "dnsOverlay")]
    dns_overlay: Option<bool>,
}

#[derive(Serialize)]
struct Controller {
    port: u16,
    secret: String,
}

impl Controller {
    fn new(port: u16, secret: &str) -> Option<Self> {
        (port != 0 && !secret.is_empty()).then(|| Self {
            port,
            secret: secret.to_owned(),
        })
    }

    fn read(core: &CoreData, info: &KernelInfo) -> Option<Self> {
        let run = info.run?;
        if info.runtime_unconfirmed || info.native || run.instance != core.instance_revision() {
            return None;
        }
        match core.extension_session().map(|s| &s.mode) {
            Some(Mode::Native { .. }) => None,
            #[cfg(target_os = "linux")]
            Some(Mode::Routed { .. }) => None,
            #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
            Some(Mode::Managed { audited, .. }) => {
                let host = audited.host()?;
                Self::new(host.controller_port, host.secret)
            }
            None => {
                if !core.process()?.bundled_current(run) {
                    return None;
                }
                Self::new(core.last_port()?, core.last_secret())
            }
        }
    }
}

/// The tray needs the transport's availability, never its credentials.
pub(crate) struct TrayFamilies {
    pub run: RunRef,
    pub active: KernelKind,
    pub targets: Vec<KernelKind>,
    pub has_controller: bool,
}

impl Session {
    pub(crate) fn tray_families(core: &CoreData) -> Option<TrayFamilies> {
        Self::snapshot(core, KernelSelection::MIHOMO).into_tray_families()
    }

    fn into_tray_families(self) -> Option<TrayFamilies> {
        Some(TrayFamilies {
            run: self.info.run?,
            active: self.info.kind,
            targets: self.info.handoff_targets,
            has_controller: self.controller.is_some(),
        })
    }

    pub(super) fn snapshot(core: &CoreData, default: KernelSelection) -> Self {
        let info = KernelInfo::snapshot(core, default);
        let controller = Controller::read(core, &info);
        Self::compose(core, info, controller)
    }

    fn compose(core: &CoreData, mut info: KernelInfo, controller: Option<Controller>) -> Self {
        #[cfg(target_os = "linux")]
        let routed = info.evidence == Evidence::RoutedReady;
        #[cfg(not(target_os = "linux"))]
        let routed = false;
        if info.run.is_some() && !info.native && !routed && controller.is_none() {
            info.run = None;
            info.caps = None;
            info.handoff_targets.clear();
            info.activation_targets.clear();
            info.can_undo_switch = false;
            info.evidence = Evidence::Unconfirmed;
            info.runtime_unconfirmed = true;
        }
        let facts = if controller.is_some() || routed {
            core.runtime_facts()
        } else {
            zephyr_kernel::control::RuntimeFacts::UNKNOWN
        };
        let active_config = info.profile(core);
        let dns_overlay = (controller.is_some() && core.extension_session().is_none())
            .then(|| core.dns_overlay_applied());
        Self {
            info,
            facts,
            controller,
            #[cfg(target_os = "linux")]
            routed_menu: match core.extension_session().map(|s| &s.mode) {
                Some(Mode::Routed { document, .. }) if routed => {
                    Some(RoutedMenu(std::sync::Arc::clone(document)))
                }
                _ => None,
            },
            active_config,
            dns_overlay,
        }
    }
}

pub(crate) fn main_document(label: &str, url: &url::Url) -> bool {
    label == "main"
        && matches!(
            (url.scheme(), url.host_str()),
            ("tauri", Some("localhost")) | ("http" | "https", Some("tauri.localhost"))
        )
        && url.port().is_none()
        && url.username().is_empty()
        && url.password().is_none()
        && matches!(url.path(), "/" | "/index.html")
}

// The macOS privileged primary has no child handle. Verify the root-owned
// launch receipt, authenticated controller and same receipt again without
// holding the state mutex or blocking a concurrent ordinary launch.
#[cfg(target_os = "macos")]
async fn privileged(
    state: &CoreState,
) -> Result<Option<(RunRef, super::supervisor::OwnedPid, Controller)>, &'static str> {
    use crate::core_manager::core::tun_manager;
    let (run, owner, controller) = {
        let core = state.0.lock().map_err(|_lock| "unavailable")?;
        if core.process().is_some()
            || core.extension_session().is_some()
            || core.started_at().is_none()
            || !tun_manager::is_tun_mode()
        {
            return Ok(None);
        }
        let port = core.last_port().ok_or("unavailable")?;
        (
            core.run_ref().ok_or("unavailable")?,
            core.privileged_owner().ok_or("unavailable")?,
            Controller::new(port, core.last_secret()).ok_or("unavailable")?,
        )
    };
    if tun_manager::current_root().await != Some(owner) {
        return Err("unavailable");
    }
    if !super::control::ready::root_health(
        Some(owner),
        controller.port,
        &controller.secret,
        std::time::Duration::from_secs(2),
    )
    .await
        || tun_manager::current_root().await != Some(owner)
    {
        return Err("unavailable");
    }
    Ok(Some((run, owner, controller)))
}

#[cfg(target_os = "macos")]
pub(crate) async fn verified_sample(
    state: &CoreState,
) -> Result<impl Fn(&CoreData) -> Option<SessionHint> + Send + 'static, &'static str> {
    let root = privileged(state).await?;
    Ok(move |core: &CoreData| {
        let Some((run, owner, controller)) = &root else {
            return SessionHint::sample(core);
        };
        if core.last_port() != Some(controller.port)
            || core.last_secret() != controller.secret
            || !crate::core_manager::core::tun_manager::is_tun_mode()
        {
            return None;
        }
        SessionHint::after_receipt(core, *run, Some(*owner))
    })
}

#[tauri::command]
pub(crate) async fn get_kernel_session(
    app: tauri::AppHandle,
    window: tauri::WebviewWindow,
    state: tauri::State<'_, CoreState>,
    settings: tauri::State<'_, crate::SettingsState>,
) -> Result<Session, &'static str> {
    use crate::core_manager::core::{
        core_process::{user_stop_count, user_stopped_since},
        CORE_START_LOCK,
    };
    let url = window.url().map_err(|_error| "unavailable")?;
    if !main_document(window.label(), &url) {
        return Err("denied");
    }
    let stop = user_stop_count();
    #[cfg(target_os = "macos")]
    let root = privileged(&state).await?;
    let _start = CORE_START_LOCK.try_lock().map_err(|_busy| "busy")?;
    let default = settings.0.lock().map_err(|_lock| "unavailable")?.kernel;
    let mut session = {
        let core = state.0.lock().map_err(|_lock| "unavailable")?;
        #[cfg(target_os = "macos")]
        let session = if let Some((run, owner, controller)) = root {
            let info = KernelInfo::snapshot(&core, default);
            if info.run != Some(run)
                || core.privileged_owner() != Some(owner)
                || info.kind != KernelKind::Mihomo
                || core.process().is_some()
                || core.last_port() != Some(controller.port)
                || core.last_secret() != controller.secret
                || !crate::core_manager::core::tun_manager::is_tun_mode()
            {
                return Err("unavailable");
            }
            Session::compose(&core, info, Some(controller))
        } else {
            Session::snapshot(&core, default)
        };
        #[cfg(not(target_os = "macos"))]
        let session = Session::snapshot(&core, default);
        session
    };
    session
        .info
        .attribute(app, session.active_config.clone(), &state)
        .await?;
    if user_stopped_since(stop) && session.info.run.is_some() {
        return Err("stopped");
    }
    Ok(session)
}

pub(crate) const STALE_WRITE: &str = "Core configuration changed before the proxy switch";

/// Capture before waiting and verify under the run-config lock before
/// changing either files or the controller.
pub(crate) struct BundledWrite {
    expected: ExpectedRun,
    stop: u64,
    #[cfg(target_os = "macos")]
    root: Option<(RunRef, super::supervisor::OwnedPid, Controller)>,
}

impl BundledWrite {
    #[cfg_attr(
        not(target_os = "macos"),
        expect(
            clippy::unused_async,
            reason = "only macOS awaits the privileged process receipt"
        )
    )]
    pub(crate) async fn capture(
        window: &tauri::WebviewWindow,
        expected: ExpectedRun,
        #[cfg(target_os = "macos")] state: &CoreState,
    ) -> Result<Self, String> {
        let url = window.url().map_err(|_error| "unavailable")?;
        if !main_document(window.label(), &url) {
            return Err("denied".to_owned());
        }
        Ok(Self {
            expected,
            stop: crate::core_manager::core::core_process::user_stop_count(),
            #[cfg(target_os = "macos")]
            root: privileged(state).await?,
        })
    }

    pub(crate) fn current(&self, core: &CoreData) -> bool {
        use crate::core_manager::core::core_process::user_stopped_since;
        let Some(run) = self.expected.bundled(core) else {
            return false;
        };
        if user_stopped_since(self.stop) || crate::prism::pipeline::core_start_in_progress() {
            return false;
        }
        #[cfg(target_os = "macos")]
        if let Some((verified, owner, controller)) = &self.root {
            return run == *verified
                && core.privileged_owner() == Some(*owner)
                && core.process().is_none()
                && core.last_port() == Some(controller.port)
                && core.last_secret() == controller.secret
                && crate::core_manager::core::tun_manager::is_tun_mode();
        }
        core.process()
            .is_some_and(|child| child.bundled_current(run))
    }
}

/// Serialize an interactive write with replacement, subscription restore and
/// synchronous Prism writers, in that order. Move both outer guards into the
/// worker so cancelling the IPC future cannot release them during the PUT.
pub(crate) async fn write_bundled<T: Send + 'static>(
    app: tauri::AppHandle,
    window: tauri::WebviewWindow,
    expected: ExpectedRun,
    uncertain: &'static str,
    write: impl FnOnce(&tauri::AppHandle, &super::control::Writer<'_>) -> Result<T, String>
        + Send
        + 'static,
) -> Result<T, String> {
    use crate::core_manager::core::{subscription::lock_mode_for_user, CORE_START_LOCK};
    use std::time::Duration;
    use tauri::Manager as _;
    let receipt = BundledWrite::capture(
        &window,
        expected,
        #[cfg(target_os = "macos")]
        &app.state::<CoreState>(),
    )
    .await?;
    let start = tokio::time::timeout(Duration::from_millis(1500), CORE_START_LOCK.lock())
        .await
        .map_err(|_timeout| STALE_WRITE)?;
    let mode = lock_mode_for_user().await?;
    tokio::task::spawn_blocking(move || {
        let _start = start;
        let _mode = mode;
        let _config = crate::config_manager::lock_run_config_within(Duration::from_secs(3))?;
        let state = app.state::<CoreState>();
        let controller = {
            let core = state.0.lock().map_err(|_lock| STALE_WRITE)?;
            if !receipt.current(&core) {
                return Err(STALE_WRITE.to_owned());
            }
            Controller::new(core.last_port().ok_or(STALE_WRITE)?, core.last_secret())
                .ok_or(STALE_WRITE)?
        };
        #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
        let peer = {
            let core = state.0.lock().map_err(|_lock| STALE_WRITE)?;
            let run = receipt.expected.bundled(&core).ok_or(STALE_WRITE)?;
            match core.process() {
                Some(child) => child.primary_peer(run),
                #[cfg(target_os = "macos")]
                None if receipt.root.is_some() => super::supervisor::PrimaryPeer::privileged(
                    run,
                    core.privileged_owner().ok_or(STALE_WRITE)?,
                ),
                None => return Err(STALE_WRITE.to_owned()),
            }
        };
        let current = || {
            state.0.lock().is_ok_and(|core| {
                receipt.current(&core)
                    && core.last_port() == Some(controller.port)
                    && core.last_secret() == controller.secret
            })
        };
        let writer = super::control::Writer::new(
            super::control::ClashApi::new(controller.port, &controller.secret),
            #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
            &peer,
            &current,
        );
        let result = write(&app, &writer)?;
        if !current() {
            return Err(uncertain.to_owned());
        }
        Ok(result)
    })
    .await
    .map_err(|_join| uncertain.to_owned())?
}

#[tauri::command]
pub(crate) async fn get_kernel_info(
    app: tauri::AppHandle,
    state: tauri::State<'_, CoreState>,
    settings: tauri::State<'_, crate::SettingsState>,
) -> Result<KernelInfo, String> {
    let _start = crate::core_manager::core::CORE_START_LOCK
        .try_lock()
        .map_err(|_busy| "busy")?;
    let default = settings
        .0
        .lock()
        .map_err(|_lock| "Kernel settings unavailable")?
        .kernel;
    let (mut info, profile) = {
        let core = state
            .0
            .lock()
            .map_err(|_error| "Kernel state unavailable")?;
        let info = KernelInfo::snapshot(&core, default);
        let profile = info.profile(&core);
        drop(core);
        (info, profile)
    };
    info.attribute(app, profile, &state).await?;
    Ok(info)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn privileged_heartbeat_cannot_adopt_a_reused_pid_or_revoke_a_later_run() {
        use crate::kernel::supervisor::OwnedPid;
        let mut core = CoreData::new();
        let owner = OwnedPid {
            pid: 4242,
            started_at: 12,
        };
        let replacement = OwnedPid {
            started_at: 13,
            ..owner
        };
        let start = std::time::Instant::now();
        core.set_started_at(Some(start));
        core.bind_privileged(owner);
        core.bind_privileged(replacement);
        assert_eq!(core.privileged_owner(), Some(owner));
        core.set_confirmed_runtime_config(Some("mode: rule".to_owned()));
        let run = core.run_ref().unwrap();
        assert_eq!(SessionHint::sample(&core), Some(SessionHint::Unconfirmed));
        assert_eq!(
            SessionHint::after_receipt(&core, run, Some(owner)),
            Some(SessionHint::Active { run })
        );
        for observed in [None, Some(replacement)] {
            assert_eq!(
                SessionHint::after_receipt(&core, run, observed),
                Some(SessionHint::Revoked { run })
            );
        }
        core.set_confirmed_runtime_config(Some("mode: global".to_owned()));
        assert_eq!(core.privileged_owner(), Some(owner));
        assert_eq!(SessionHint::after_receipt(&core, run, None), None);
        core.set_started_at(Some(start + std::time::Duration::from_secs(1)));
        assert!(core.privileged_owner().is_none());
        core.bind_privileged(replacement);
        core.set_confirmed_runtime_config(Some("mode: rule".to_owned()));
        assert_eq!(SessionHint::after_receipt(&core, run, Some(owner)), None);
        core.set_started_at(None);
        assert!(core.privileged_owner().is_none());
    }

    #[test]
    fn writes_bind_the_exact_session_process_and_apply_even_on_a_reused_port(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use std::time::{Duration, Instant};
        let mut core = CoreData::new();
        let started = Instant::now();
        core.set_started_at(Some(started));
        core.set_last_port(Some(9090));
        core.set_confirmed_runtime_config(Some("mode: rule".to_owned()));
        let first = core.run_ref().ok_or("no first run")?;
        let input = serde_json::to_value(first)?;
        let expected: ExpectedRun = serde_json::from_value(input.clone())?;
        assert_eq!(expected.bundled(&core), Some(first));
        // A profile edit cannot use a matching run without a live process.
        let receipt = BundledWrite {
            expected: serde_json::from_value(input.clone())?,
            stop: crate::core_manager::core::core_process::user_stop_count(),
            #[cfg(target_os = "macos")]
            root: None,
        };
        assert!(!receipt.current(&core));
        for field in ["session", "instance", "apply"] {
            let mut missing = input.clone();
            missing.as_object_mut().ok_or("no run")?.remove(field);
            assert!(serde_json::from_value::<ExpectedRun>(missing).is_err());
        }
        let mut foreign = input;
        foreign["session"] = "different".into();
        assert!(serde_json::from_value::<ExpectedRun>(foreign)?
            .bundled(&core)
            .is_none());
        core.set_confirmed_runtime_config(Some("mode: global".to_owned()));
        assert!(expected.bundled(&core).is_none());
        let current: ExpectedRun = serde_json::from_value(serde_json::to_value(core.run_ref())?)?;
        core.mark_runtime_reload_unconfirmed();
        assert!(current.bundled(&core).is_none());
        core.set_started_at(Some(started + Duration::from_secs(1)));
        core.set_confirmed_runtime_config(Some("mode: rule".to_owned()));
        assert_eq!(core.last_port(), Some(9090));
        assert!(expected.bundled(&core).is_none());
        Ok(())
    }

    #[test]
    fn only_the_local_main_document_may_request_a_session() -> Result<(), url::ParseError> {
        for source in [
            "tauri://localhost/",
            "http://tauri.localhost/index.html",
            "https://tauri.localhost/",
        ] {
            let url = url::Url::parse(source)?;
            assert!(main_document("main", &url));
            assert!(!main_document("other", &url));
        }
        for source in [
            "https://tauri.localhost.example/",
            "http://localhost/",
            "tauri://localhost/another.html",
            "http://tauri.localhost:8181/",
            "tauri://user@localhost/",
        ] {
            assert!(!main_document("main", &url::Url::parse(source)?));
        }
        Ok(())
    }

    #[test]
    fn profile_kernel_attribution_distinguishes_unknown_and_rejects_late_metadata() {
        let mut core = CoreData::new();
        core.set_started_at(Some(std::time::Instant::now()));
        core.set_last_config_path(Some("private.yaml".to_owned()));
        core.set_confirmed_runtime_config(Some("mode: rule".to_owned()));
        let mut info = KernelInfo::snapshot(&core, KernelSelection::MIHOMO);
        assert_eq!(info.profile(&core).as_deref(), Some("private.yaml"));
        assert_eq!(info.accept_override(&core, Ok(None)), Ok(()));
        assert!(info.profile_override_known && info.profile_override.is_none());
        assert_eq!(
            info.accept_override(&core, Ok(Some(KernelKind::Mihomo))),
            Ok(())
        );
        assert_eq!(info.profile_override, Some(KernelKind::Mihomo));
        assert!(!serde_json::to_string(&info)
            .unwrap()
            .contains("private.yaml"));
        assert_eq!(info.accept_override(&core, Err("metadata")), Ok(()));
        assert!(!info.profile_override_known && info.profile_override.is_none());
        assert_eq!(info.run, core.run_ref());
        core.set_confirmed_runtime_config(Some("mode: global".to_owned()));
        assert_eq!(info.accept_override(&core, Ok(None)), Err("busy"));
    }

    #[test]
    fn info_only_includes_confirmed_metadata() -> Result<(), serde_json::Error> {
        let mut core = CoreData::new();
        assert_eq!(SessionHint::sample(&core), Some(SessionHint::Stopped));
        let initial = KernelInfo::snapshot(&core, KernelSelection::MIHOMO);
        assert_eq!(initial.kind, KernelKind::Mihomo);
        assert_eq!(
            initial.caps.as_ref().unwrap().control,
            zephyr_kernel::ControlDialect::ClashMihomo
        );
        assert_eq!(
            initial.caps.as_ref().unwrap().group_kinds,
            &[
                zephyr_kernel::GroupKind::Select,
                zephyr_kernel::GroupKind::UrlTest,
                zephyr_kernel::GroupKind::Fallback,
                zephyr_kernel::GroupKind::LoadBalance,
            ]
        );
        assert!(initial.version.is_none());
        assert!(initial.run.is_none());
        assert_eq!(initial.evidence, Evidence::Stopped);
        assert!(initial.handoff_targets.is_empty());
        assert!(initial.activation_targets.is_empty());
        core.set_started_at(Some(std::time::Instant::now()));
        assert_eq!(SessionHint::sample(&core), Some(SessionHint::Unconfirmed));
        core.set_last_secret("private-token".to_owned());
        core.set_confirmed_runtime_config(Some("private-config".to_owned()));
        let live = KernelInfo::snapshot(&core, KernelSelection::MIHOMO);
        assert_eq!(live.run, core.run_ref());
        assert_eq!(live.evidence, Evidence::Applied);
        assert_eq!(live.diagnostic_count, Some(0));
        assert!(!serde_json::to_string(&live)?.contains("private-"));
        core.set_last_proxy_endpoint(Some(zephyr_kernel::control::ProxyEndpoint::http(8010)));
        let missing = Session::snapshot(&core, KernelSelection::MIHOMO);
        assert!(missing.controller.is_none());
        assert!(missing.info.run.is_none() && missing.info.runtime_unconfirmed);
        assert_eq!(missing.facts, zephyr_kernel::control::RuntimeFacts::UNKNOWN);
        assert!(!serde_json::to_string(&missing)?.contains("private-"));
        core.mark_runtime_reload_unconfirmed();
        let lost = KernelInfo::snapshot(&core, KernelSelection::MIHOMO);
        assert!(lost.runtime_unconfirmed);
        assert!(lost.run.is_none());
        assert_eq!(lost.evidence, Evidence::Unconfirmed);
        assert!(lost.handoff_targets.is_empty());
        assert!(lost.activation_targets.is_empty());
        assert!(lost.diagnostic_count.is_none());
        Ok(())
    }
}
