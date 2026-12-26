//! Discovery is public metadata. Only the main application document may
//! retrieve the complete live session, including its controller credentials.
use super::{state::RunRef, supervisor::native::NativeObservation};
use crate::core_manager::core::session::{ExtensionSession, Mode};
use crate::core_manager::{CoreData, CoreState};
use serde::Serialize;
use zephyr_kernel::{Kernel, KernelCaps, KernelKind, KernelSelection};

/// Small enough to piggyback on the existing heartbeat. A missed event can
/// prompt a fresh authorized read, without polling credentials or profiles.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub(crate) enum SessionHint {
    Stopped,
    Unconfirmed,
    Active { run: RunRef },
}

impl SessionHint {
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
            // Privileged macOS processes have a separate receipt. Only the
            // authorized reader can verify it with a controller challenge.
            None => cfg!(target_os = "macos") && core.extension_session().is_none(),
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
    LocalHandshakes { count: usize },
    ManagedReady,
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
pub(crate) struct KernelInfo {
    kind: KernelKind,
    display_name: &'static str,
    default: KernelSelection,
    profile_override: Option<KernelKind>,
    run: Option<RunRef>,
    /// The bundled version is not proof of the installed version.
    version: Option<String>,
    /// None for native documents or an unconfirmed extension generation.
    caps: Option<KernelCaps>,
    evidence: Evidence,
    native: bool,
    runtime_unconfirmed: bool,
    diagnostic_count: Option<usize>,
}

impl KernelInfo {
    pub(super) fn snapshot(core: &CoreData, default: KernelSelection) -> Self {
        let mut info = Self {
            kind: core.kernel(),
            display_name: core.kernel().id(),
            default,
            profile_override: None,
            run: core.run_ref(),
            version: None,
            caps: None,
            evidence: Evidence::Unconfirmed,
            native: false,
            runtime_unconfirmed: true,
            diagnostic_count: None,
        };
        if let Some(session) = core.extension_session() {
            info.native = matches!(session.mode, Mode::Native { .. });
            if info.extension(core, session).is_none() {
                info.run = None;
            }
        } else if core.kernel() == KernelKind::Mihomo {
            info.display_name = Kernel::default().descriptor().display_name;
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
            }
        }
        info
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
        Some(())
    }
}

/// IPC response only. Never log, persist, broadcast or derive Debug.
#[derive(Serialize)]
pub(crate) struct Session {
    info: KernelInfo,
    facts: zephyr_kernel::control::RuntimeFacts,
    controller: Option<Controller>,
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

impl Session {
    pub(super) fn snapshot(core: &CoreData, default: KernelSelection) -> Self {
        let info = KernelInfo::snapshot(core, default);
        let controller = Controller::read(core, &info);
        Self::compose(core, info, controller)
    }

    fn compose(core: &CoreData, mut info: KernelInfo, controller: Option<Controller>) -> Self {
        if info.run.is_some() && !info.native && controller.is_none() {
            info.run = None;
            info.caps = None;
            info.evidence = Evidence::Unconfirmed;
            info.runtime_unconfirmed = true;
        }
        let facts = if controller.is_some() {
            core.runtime_facts()
        } else {
            zephyr_kernel::control::RuntimeFacts::UNKNOWN
        };
        let active_config =
            info.run
                .and_then(|_| match core.extension_session().map(|s| &s.mode) {
                    #[cfg(target_os = "linux")]
                    Some(Mode::Managed { binding, .. }) => Some(binding.profile.clone()),
                    Some(Mode::Native { .. }) => None,
                    None => core.last_config_path().map(str::to_owned),
                });
        let dns_overlay = (controller.is_some() && core.extension_session().is_none())
            .then(|| core.dns_overlay_applied());
        Self {
            info,
            facts,
            controller,
            active_config,
            dns_overlay,
        }
    }
}

fn main_document(label: &str, url: &url::Url) -> bool {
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
async fn privileged(state: &CoreState) -> Result<Option<(RunRef, Controller)>, &'static str> {
    use crate::core_manager::core::{core_process, tun_manager};
    use crate::kernel::supervisor::macos_root;
    let (run, controller) = {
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
            Controller::new(port, core.last_secret()).ok_or("unavailable")?,
        )
    };
    let exe = tun_manager::last_root_core_exe().ok_or("unavailable")?;
    let receipt = || {
        macos_root::recorded(&exe)
            .ok()
            .flatten()
            .ok_or("unavailable")
    };
    let before = receipt()?;
    if !core_process::authenticated_health_check_once(
        controller.port,
        &controller.secret,
        std::time::Duration::from_secs(2),
    )
    .await
        || before != receipt()?
    {
        return Err("unavailable");
    }
    Ok(Some((run, controller)))
}

#[tauri::command]
pub(crate) async fn get_kernel_session(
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
    let session = {
        let core = state.0.lock().map_err(|_lock| "unavailable")?;
        #[cfg(target_os = "macos")]
        let session = if let Some((run, controller)) = root {
            let info = KernelInfo::snapshot(&core, default);
            if info.run != Some(run)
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
    if user_stopped_since(stop) && session.info.run.is_some() {
        return Err("stopped");
    }
    Ok(session)
}

#[tauri::command]
#[allow(clippy::needless_pass_by_value)] // Tauri injects State by value.
pub(crate) fn get_kernel_info(
    state: tauri::State<'_, CoreState>,
    settings: tauri::State<'_, crate::SettingsState>,
) -> Result<KernelInfo, String> {
    let default = settings
        .0
        .lock()
        .map_err(|_lock| "Kernel settings unavailable")?
        .kernel;
    let core = state
        .0
        .lock()
        .map_err(|_error| "Kernel state unavailable")?;
    let info = KernelInfo::snapshot(&core, default);
    drop(core);
    Ok(info)
}

#[cfg(test)]
mod tests {
    use super::*;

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
        assert!(lost.diagnostic_count.is_none());
        Ok(())
    }
}
