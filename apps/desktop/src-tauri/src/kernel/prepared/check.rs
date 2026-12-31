//! Check a confirmed injected profile. IPC carries intent, the expected
//! generation for every live handoff and a channel for cancellation.
use super::{managed, providers, AppHandle, Base, CoreData, CoreState, Issue, Ready};
use crate::kernel::commands::{ExpectedRun, SELECTABLE};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use std::{collections::BTreeSet, path::PathBuf, sync::Arc};
use tauri::Manager as _;
use zephyr_kernel::{
    managed::{AuditIssue, PathIssue, PrepareIssue, ProviderRef, RuleIssue, TranslationIssue},
    ImpactCode, KernelKind,
};

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Intent {
    Check {
        kind: KernelKind,
    },
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    Switch {
        kind: KernelKind,
        run: ExpectedRun,
    },
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    Version {
        kind: KernelKind,
        tag: String,
        archive: String,
        run: ExpectedRun,
    },
    #[cfg(target_os = "linux")]
    Select {
        group: usize,
        member: usize,
        run: ExpectedRun,
    },
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    Preference {
        change: crate::core_manager::core::kernel_preference::Change,
        run: ExpectedRun,
    },
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Blocked {
    State(Issue),
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    ProfileLoss {
        dropped: usize,
        stale: usize,
        impacts: usize,
        retain: bool,
    },
    UnsupportedTarget,
    Source,
    DnsEnhancedMode,
    MissingPermission,
    Dependency,
    Translation,
    GroupExpansionLimit(usize),
    RepeatedAutomaticMember(usize),
    GroupUdpPolicy(usize),
    AmbiguousMember(usize),
    ProviderSizeLimit(ProviderRef),
    HostSizeLimit,
    CacheUnavailable,
    Protection,
    Audit(AuditLocation),
    RuleSet,
}

// Keep all profile-controlled strings out of the IPC error. Indices refer
// to the indicated section, never to the flattened provider list.
#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
enum Section {
    Rule,
    Proxy,
    ProxyProvider,
    Group,
    Selection,
    Global,
    OutputSelector,
    Graph,
    Listener,
    Dns,
    Resource,
    Translation,
}

#[derive(Clone, Copy, Serialize)]
pub(crate) struct AuditLocation {
    section: Section,
    pub(super) code: ImpactCode,
    #[serde(skip_serializing_if = "Option::is_none")]
    index: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    member: Option<usize>,
}

impl From<AuditIssue> for AuditLocation {
    fn from(issue: AuditIssue) -> Self {
        let (section, code, index) = match issue {
            AuditIssue::Route(route) => (Section::Rule, route.code, Some(route.source)),
            AuditIssue::Provider(node, code) => {
                return Self {
                    section: Section::ProxyProvider,
                    code,
                    index: Some(node.provider),
                    member: Some(node.member),
                };
            }
            AuditIssue::Path(path) => match path {
                PathIssue::Graph => (Section::Graph, ImpactCode::PathUnknown, None),
                PathIssue::Selector(i) => {
                    (Section::OutputSelector, ImpactCode::SelectionLost, Some(i))
                }
                PathIssue::Global(code) => (Section::Global, code, None),
                PathIssue::Proxy(i, code) => (Section::Proxy, code, Some(i)),
                PathIssue::Group(i, code) => (Section::Group, code, Some(i)),
                PathIssue::Selection(i, code) => (Section::Selection, code, Some(i)),
            },
            AuditIssue::Listener(code) => (Section::Listener, code, None),
            AuditIssue::Dns(code) => (Section::Dns, code, None),
            AuditIssue::UnboundResource => (Section::Resource, ImpactCode::ProtectionLost, None),
            AuditIssue::Translation => (Section::Translation, ImpactCode::PathUnknown, None),
        };
        Self {
            section,
            code,
            index,
            member: None,
        }
    }
}

impl From<Issue> for Blocked {
    fn from(issue: Issue) -> Self {
        Self::State(issue)
    }
}

impl From<managed::Error> for Blocked {
    fn from(error: managed::Error) -> Self {
        use providers::{Failure, Issue as Problem};
        match error {
            managed::Error::State(issue) => Self::State(issue),
            managed::Error::Prepare(problem) => match problem {
                Problem::ProviderSizeLimit(at)
                | Problem::Rule(RuleIssue::ProviderSizeLimit(at))
                | Problem::Prepare(PrepareIssue::Rules(RuleIssue::ProviderSizeLimit(at))) => {
                    Self::ProviderSizeLimit(at)
                }
                Problem::CacheUnavailable => Self::CacheUnavailable,
                Problem::Check => Self::State(Issue::Check),
                Problem::Worker => Self::State(Issue::Unavailable),
                Problem::Fetch(failure) => match failure {
                    Failure::Policy => Self::MissingPermission,
                    Failure::BodyLimit => Self::HostSizeLimit,
                    Failure::Busy => Self::State(Issue::Busy),
                    Failure::Cancelled => Self::State(Issue::Cancelled),
                    Failure::StaleRun => Self::State(Issue::Stale),
                    Failure::Expired => Self::State(Issue::Expired),
                    Failure::Invalid | Failure::Offline | Failure::Limit | Failure::File => {
                        Self::Dependency
                    }
                },
                Problem::Source(issue) | Problem::Prepare(PrepareIssue::Translate(issue)) => {
                    match issue {
                        TranslationIssue::GroupExpansionLimit(i) => Self::GroupExpansionLimit(i),
                        TranslationIssue::GroupUdpPolicy(i) => Self::GroupUdpPolicy(i),
                        TranslationIssue::RepeatedAutomaticMember(i) => {
                            Self::RepeatedAutomaticMember(i)
                        }
                        TranslationIssue::AmbiguousMember(i) => Self::AmbiguousMember(i),
                        TranslationIssue::ProviderSizeLimit(at) => Self::ProviderSizeLimit(at),
                        TranslationIssue::Provider => Self::Dependency,
                        TranslationIssue::InvalidSource => Self::Source,
                        TranslationIssue::DnsEnhancedMode => Self::DnsEnhancedMode,
                        TranslationIssue::MissingFeature(_)
                        | TranslationIssue::UnsupportedBuild
                        | TranslationIssue::AmbiguousName
                        | TranslationIssue::Native(_)
                        | TranslationIssue::InvalidOutput => Self::Translation,
                    }
                }
                Problem::Prepare(PrepareIssue::Unsupported) => Self::UnsupportedTarget,
                Problem::Prepare(PrepareIssue::Host(_)) => Self::Protection,
                Problem::Audit(issue) => Self::Audit(issue.into()),
                Problem::Prepare(PrepareIssue::Rules(_)) | Problem::Rule(_) => Self::RuleSet,
            },
        }
    }
}

struct Snapshot {
    profile: String,
    text: Arc<crate::kernel::state::AcceptedText>,
    port: u16,
    secret: String,
    revision: u64,
}

impl Snapshot {
    fn capture(core: &CoreData, base: Base) -> Result<Self, Issue> {
        base.require(Base::capture(core)?)?;
        let run = base.run.ok_or(Issue::Unconfirmed)?;
        let applied = core.applied().ok_or(Issue::Unconfirmed)?;
        if core.kernel() != KernelKind::Mihomo
            || applied.run != run
            || (core.dns_overlay_applied() && applied.text.dns_input.is_none())
        {
            return Err(Issue::Unconfirmed);
        }
        Ok(Self {
            profile: core
                .last_config_path()
                .filter(|v| !v.is_empty())
                .ok_or(Issue::Selection)?
                .to_owned(),
            text: Arc::clone(&applied.text),
            port: core
                .last_port()
                .filter(|p| *p != 0)
                .ok_or(Issue::Unconfirmed)?,
            secret: core.last_secret().to_owned(),
            revision: run.apply,
        })
    }

    fn request(self, home: PathBuf) -> Result<managed::Request, Issue> {
        self.build(home, None, providers::Launch::default())
    }

    fn build(
        self,
        home: PathBuf,
        live: Option<zephyr_kernel::managed::BundledSelections>,
        launch: providers::Launch,
    ) -> Result<managed::Request, Issue> {
        // Work on the exact accepted input after releasing the state lock.
        // A rendered projection may already have discarded target variants.
        let source = live.as_ref().map_or_else(
            || Arc::<str>::from(self.text.effective()),
            zephyr_kernel::managed::BundledSelections::target_source,
        );
        let speed = if launch.elevated {
            // The projection already verified and removed the host listener.
            None
        } else {
            let yaml = serde_yaml::from_str(&source).map_err(|_error| Issue::Read)?;
            self.text.speed.as_deref().cloned().or_else(|| {
                crate::speed_test::managed_speed_test(&yaml).map(providers::Speed::from)
            })
        };
        let (intent, selection_revision, source_revision, selections) = if let Some(choices) = live
        {
            let profile = self
                .text
                .profile
                .as_ref()
                .filter(|p| p.name == self.profile)
                .ok_or(Issue::RebuildProfile)?;
            (
                managed::Intent::Activate,
                Some(choices.revision()),
                Sha256::digest(profile.original.as_bytes()).into(),
                providers::Selections::Bundled(Arc::new(choices)),
            )
        } else {
            (
                managed::Intent::Check,
                None,
                Sha256::digest(source.as_bytes()).into(),
                providers::Selections::default(),
            )
        };
        Ok(managed::Request {
            target: super::NATIVE,
            intent,
            sequence: self.revision,
            selection_revision,
            host_revision: None,
            preference: None,
            activation: None,
            source_revision,
            profile: self.profile,
            input: Arc::new(providers::Input {
                source,
                controller_port: self.port,
                secret: self.secret,
                speed,
                launch,
                approved_native_revision: None,
                selections,
            }),
            home,
            files: BTreeSet::new(),
            private_urls: BTreeSet::new(),
            build: None,
        })
    }
}

// Platforms without accepted-socket ownership evidence leave the field
// unchecked. Never send credentials to a replacement listener on that port.
#[cfg(any(target_os = "linux", windows, target_os = "macos"))]
pub(super) async fn read_selectors(
    app: &AppHandle,
    base: Base,
    active: &(impl Fn() -> bool + Send + Sync),
    port: u16,
    secret: &str,
) -> Option<hyper::body::Bytes> {
    let peer = {
        let state = app.state::<CoreState>();
        let core = state.0.try_lock().ok()?;
        if secret.is_empty()
            || core.last_port() != Some(port)
            || core.last_secret() != secret
            || Base::capture(&core).ok()? != base
        {
            return None;
        }
        core.process()?.primary_peer(base.run?)
    };
    crate::kernel::control::ready::selectors(&peer, port, secret, || {
        active()
            && app.state::<CoreState>().0.try_lock().is_ok_and(|core| {
                Base::capture(&core).ok() == Some(base)
                    && core.last_port() == Some(port)
                    && core.last_secret() == secret
            })
    })
    .await
}

#[cfg(any(target_os = "linux", windows, target_os = "macos"))]
#[derive(Clone, Copy)]
pub(super) enum Target<'a> {
    Exact(KernelKind),
    Preference(&'a crate::core_manager::core::kernel_preference::Change),
}

#[cfg(any(target_os = "linux", windows, target_os = "macos"))]
pub(super) fn switch_request(
    app: &AppHandle,
    requested: Target<'_>,
    base: Base,
    active: &dyn Fn() -> bool,
) -> Result<(managed::Request, Arc<crate::kernel::state::AcceptedText>), Issue> {
    use crate::kernel::supervisor::bundled::Capture;
    let slot = app.state::<CoreState>();
    let state = slot.0.lock().map_err(|_error| Issue::Unavailable)?;
    if state.extension_session().is_some() {
        drop(state);
        return super::profile::switch_request(app, requested, base, active);
    }
    let snapshot = Snapshot::capture(&state, base)?;
    let capture = Capture::read(&state).ok_or(Issue::RebuildProfile)?;
    drop(state);
    let (target, preference) = match requested {
        Target::Exact(kind) => (kind, None),
        Target::Preference(change) => {
            let (edit, kind) = super::cold::preference::resolve(app, &snapshot.profile, change)?;
            (kind, Some(edit))
        }
    };
    if target == KernelKind::Mihomo || !SELECTABLE.contains(&target) {
        return Err(Issue::Selection);
    }
    let (choices, stamp, launch) = super::cold::switch_choices(app, base, capture, target, active)?;
    let paths = crate::core_manager::resolve_app_paths(app).map_err(|_error| Issue::Unavailable)?;
    let text = Arc::clone(&snapshot.text);
    let mut request = snapshot.build(paths.core_dir, Some(choices), launch)?;
    request.target = target;
    request.preference = preference;
    request.host_revision = Some(stamp);
    Ok((request, text))
}

#[tauri::command]
pub(crate) async fn preflight_kernel(
    app: AppHandle,
    window: tauri::WebviewWindow,
    intent: Intent,
    on_started: tauri::ipc::Channel<String>,
) -> Result<Ready, Blocked> {
    super::require_main(&window)?;
    preflight(app, intent, on_started).await
}

impl Intent {
    // Reject unsupported IPC before reserving a preview and superseding live work.
    fn scope(&self) -> Result<(Option<&ExpectedRun>, Option<KernelKind>), Blocked> {
        let (run, target) = match self {
            Self::Check {
                kind: KernelKind::Mihomo,
            } => return Err(Blocked::UnsupportedTarget),
            Self::Check { kind } => (None, Some(*kind)),
            #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
            Self::Switch { kind, run } | Self::Version { kind, run, .. } => {
                (Some(run), Some(*kind))
            }
            #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
            Self::Preference { run, .. } => (Some(run), None),
            #[cfg(target_os = "linux")]
            Self::Select { run, .. } => (Some(run), None),
        };
        if target.is_some_and(|kind| !SELECTABLE.contains(&kind)) {
            return Err(Blocked::UnsupportedTarget);
        }
        Ok((run, target))
    }
}

pub(super) async fn preflight(
    app: AppHandle,
    intent: Intent,
    on_started: tauri::ipc::Channel<String>,
) -> Result<Ready, Blocked> {
    let (expected, target) = intent.scope()?;
    let operation = managed::Operation::begin(&app, expected)?;
    let trace = super::diagnostics::Trace::begin(&app, operation.plan, target);
    let result = prepare(app, intent, on_started, operation).await;
    if let Err(reason) = &result {
        trace.audit(reason);
    }
    trace.prepared(&result);
    result
}

async fn prepare(
    app: AppHandle,
    intent: Intent,
    on_started: tauri::ipc::Channel<String>,
    operation: managed::Operation,
) -> Result<Ready, Blocked> {
    on_started
        .send(operation.ticket().to_string())
        .map_err(|_error| Issue::Cancelled)?;
    #[cfg(target_os = "linux")]
    if let Intent::Select { group, member, .. } = &intent {
        return operation
            .reselect(*group, *member)
            .await
            .map_err(Into::into);
    }
    let base = operation.base;
    let active = operation.work.observer();
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    if let Intent::Version {
        kind, tag, archive, ..
    } = intent
    {
        let host = app.clone();
        let request = super::worker(move || {
            super::profile::version_request(&host, base, kind, &tag, &archive, &active)
        })
        .await?;
        let ready = operation.prepare(request, None).await?;
        if let Some(reason) = ready
            .managed
            .as_ref()
            .and_then(managed::Review::activation_blocker)
        {
            super::PreparedChange::cancel(
                &app,
                super::Uuid::parse_str(&ready.plan_id).map_err(|_id| Issue::Stale)?,
            )?;
            return Err(reason);
        }
        return Ok(ready);
    }
    let request = super::worker(move || {
        if !active() {
            return Err(Issue::Cancelled);
        }
        #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
        if !matches!(
            intent,
            Intent::Check {
                kind: super::NATIVE
            }
        ) {
            let target = match &intent {
                Intent::Preference { change, .. } => Target::Preference(change),
                #[cfg(target_os = "linux")]
                Intent::Select { .. } => return Err(Issue::Selection),
                Intent::Version { .. } => return Err(Issue::Selection),
                Intent::Check { kind } | Intent::Switch { kind, .. } => Target::Exact(*kind),
            };
            let (mut request, _) = switch_request(&app, target, base, &active)?;
            if matches!(intent, Intent::Check { .. }) {
                request.intent = managed::Intent::Check;
            }
            super::cold::confirm_switch(&app, &request)?;
            return Ok(request);
        }
        let state = app.state::<CoreState>();
        let core = state.0.lock().map_err(|_error| Issue::Unavailable)?;
        let snapshot = Snapshot::capture(&core, base)?;
        drop(core);
        let paths =
            crate::core_manager::resolve_app_paths(&app).map_err(|_error| Issue::Unavailable)?;
        snapshot.request(paths.core_dir)
    })
    .await?;
    operation.prepare(request, None).await.map_err(Into::into)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn managed_tun_switch_requires_live_choices_and_explicit_activation() {
        use crate::kernel::state::{AcceptedText, ProfileSource};
        use zephyr_kernel::{control::Mode, managed::BundledSelections, mihomo::Choices};
        let doc =
            "mixed-port: 7890\ntun: {enable: false, strict-route: true}\nrules: ['MATCH,DIRECT']\n";
        let body = br#"{"proxies":{
            "GLOBAL":{"name":"GLOBAL","type":"Selector","provider-name":"","dialer-proxy":"","all":["DIRECT"],"now":"DIRECT"},
            "DIRECT":{"name":"DIRECT","type":"Direct","provider-name":"","dialer-proxy":""}}}"#;
        let choices = Choices::read(doc, body, br#"{"providers":{}}"#).unwrap();
        let live = BundledSelections::bind("a.yaml", doc, Mode::Rule, choices.into()).unwrap();
        let ordinary = live.revision();
        let device = live.into_private_tun(None).unwrap();
        let mut text = AcceptedText::new(Arc::from(doc));
        text.profile = Some(Arc::new(ProfileSource {
            name: "a.yaml".into(),
            original: doc.into(),
        }));
        let snapshot = Snapshot {
            profile: "a.yaml".into(),
            text: Arc::new(text),
            port: 19090,
            secret: "test".into(),
            revision: 17,
        };
        let launch = providers::Launch {
            elevated: true,
            ..providers::Launch::default()
        };
        let mut plan = snapshot
            .build(PathBuf::new(), Some(device), launch)
            .unwrap();
        assert!(plan.device_switch());
        assert!(plan.input.speed.is_none());
        let delivered: serde_yaml::Value = serde_yaml::from_str(&plan.input.source).unwrap();
        assert_eq!(delivered["mixed-port"].as_u64(), Some(0));
        assert_eq!(delivered["tun"]["enable"].as_bool(), Some(true));
        for intent in [
            managed::Intent::Restart,
            managed::Intent::Check,
            managed::Intent::Reapply,
        ] {
            plan.intent = intent;
            assert!(!plan.device_switch());
        }
        plan.intent = managed::Intent::Activate;
        plan.selection_revision = Some(ordinary);
        assert!(!plan.device_switch());
    }

    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    #[test]
    fn preflight_scope_requires_live_authority_and_a_host_target() -> Result<(), serde_json::Error>
    {
        for kind in KernelKind::ALL {
            let supported = kind != KernelKind::Xray || cfg!(target_os = "linux");
            for action in ["switch", "version"] {
                let mut input = json!({"action": action, "kind":kind,
                    "run":{"session":"live", "instance":1, "apply":0}});
                if action == "version" {
                    input["tag"] = json!("v1.14.11");
                    input["archive"] = json!("a".repeat(64));
                }
                let intent = serde_json::from_value::<Intent>(input)?;
                match intent.scope() {
                    Ok((Some(_), Some(target))) => assert!(supported && target == kind),
                    Err(Blocked::UnsupportedTarget) => assert!(!supported),
                    _ => panic!("unexpected preflight scope"),
                }
            }
            assert_eq!(
                Intent::Check { kind }.scope().is_ok(),
                supported && kind != KernelKind::Mihomo
            );
        }
        Ok(())
    }

    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    #[test]
    fn version_preflight_requires_a_run_and_only_accepts_build_coordinates() {
        let input = json!({
            "action":"version", "kind":super::super::NATIVE, "tag":"v1.14.11",
            "archive":"a".repeat(64), "run":{"session":"old", "instance":2, "apply":3}
        });
        assert!(serde_json::from_value::<Intent>(input.clone()).is_ok());
        for field in [
            "run",
            "tag",
            "archive",
            "build",
            "profile",
            "source",
            "files",
            "privateUrls",
        ] {
            let mut bad = input.clone();
            bad[field] = serde_json::Value::Null;
            assert!(serde_json::from_value::<Intent>(bad).is_err());
        }
    }

    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    #[test]
    fn profile_kernel_preflight_rejects_supplied_authority() {
        let input = json!({
            "action": "preference",
            "change": {"action":"set_default", "kind": super::super::NATIVE},
            "run": {"session":"old", "instance":2, "apply":3}
        });
        assert!(serde_json::from_value::<Intent>(input.clone()).is_ok());
        for field in [
            "kind",
            "hostRevision",
            "preference",
            "target",
            "files",
            "profile",
        ] {
            let mut bad = input.clone();
            bad[field] = json!("untrusted");
            assert!(serde_json::from_value::<Intent>(bad).is_err());
        }
        let mut missing = input;
        missing["run"] = serde_json::Value::Null;
        assert!(serde_json::from_value::<Intent>(missing).is_err());
    }

    #[test]
    fn audit_failures_only_serialize_coordinates_and_stable_codes() -> Result<(), serde_json::Error>
    {
        use zephyr_kernel::managed::{ProviderNode, RouteIssue};
        let code = ImpactCode::ProtectionLost;
        let encode = |issue| {
            serde_json::to_value(Blocked::from(managed::Error::Prepare(
                providers::Issue::Audit(issue),
            )))
        };
        for source in [0, 17] {
            assert_eq!(
                encode(AuditIssue::Route(RouteIssue { source, code }))?,
                json!({"audit":{"section":"rule","index":source,"code":"protection_lost"}})
            );
        }
        for (issue, section) in [
            (AuditIssue::Listener(code), "listener"),
            (AuditIssue::Dns(code), "dns"),
        ] {
            assert_eq!(
                encode(issue)?,
                json!({"audit":{"section":section,"code":"protection_lost"}})
            );
        }
        assert_eq!(
            encode(AuditIssue::Path(PathIssue::Group(
                5,
                ImpactCode::GroupLosesExit
            )))?,
            json!({"audit":{"section":"group","index":5,"code":"group_loses_exit"}})
        );
        assert_eq!(
            encode(AuditIssue::Provider(
                ProviderNode {
                    provider: 2,
                    member: 8
                },
                ImpactCode::DialerLost
            ))?,
            json!({"audit":{"section":"proxy_provider","index":2,"member":8,"code":"dialer_lost"}})
        );
        Ok(())
    }

    #[test]
    fn desktop_preflight_arguments_use_the_real_channel_parser() -> Result<(), serde_json::Error> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase", deny_unknown_fields)]
        struct Args {
            intent: Intent,
            on_started: tauri::ipc::JavaScriptChannelId,
        }
        let args: Args = serde_json::from_str(include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../src/kernel-client/preflight.test.json"
        )))?;
        assert!(matches!(args.intent, Intent::Check { kind } if kind == super::super::NATIVE));
        let _ticket_channel = args.on_started;
        Ok(())
    }

    #[test]
    fn check_accepts_only_a_target_and_reports_indices_without_payloads(
    ) -> Result<(), serde_json::Error> {
        for action in ["check", "switch"] {
            if action == "switch" && !cfg!(any(target_os = "linux", windows, target_os = "macos")) {
                continue;
            }
            let mut check = json!({"action": action, "kind": super::super::NATIVE.id()});
            if action == "switch" {
                assert!(serde_json::from_value::<Intent>(check.clone()).is_err());
                check["run"] = json!({"session":"live", "instance":1, "apply":0});
            }
            assert!(serde_json::from_value::<Intent>(check.clone()).is_ok());
            for key in [
                "profile",
                "files",
                "source",
                "privateUrls",
                "build",
                "approvedNativeRevision",
                "acceptedStale",
                "hostRevision",
            ] {
                let mut bad = check.clone();
                if let Some(map) = bad.as_object_mut() {
                    map.insert(key.to_owned(), json!("private"));
                }
                assert!(serde_json::from_value::<Intent>(bad).is_err());
            }
        }
        assert!(serde_json::from_value::<Intent>(
            json!({"action":"activate","kind":super::super::NATIVE.id()})
        )
        .is_err());
        let udp = Blocked::from(managed::Error::Prepare(providers::Issue::Source(
            TranslationIssue::GroupUdpPolicy(1),
        )));
        assert_eq!(serde_json::to_value(udp)?, json!({"group_udp_policy": 1}));
        let issue = TranslationIssue::AmbiguousMember(7);
        let blocked = Blocked::from(managed::Error::Prepare(providers::Issue::Prepare(
            PrepareIssue::Translate(issue),
        )));
        assert_eq!(
            serde_json::to_value(blocked)?,
            json!({"ambiguous_member":7})
        );
        Ok(())
    }

    #[test]
    fn download_and_binding_limits_have_the_same_redacted_response() -> Result<(), serde_json::Error>
    {
        let at = ProviderRef::Rule(7);
        for issue in [
            providers::Issue::ProviderSizeLimit(at),
            providers::Issue::Source(TranslationIssue::ProviderSizeLimit(at)),
            providers::Issue::Rule(RuleIssue::ProviderSizeLimit(at)),
            providers::Issue::Prepare(PrepareIssue::Rules(RuleIssue::ProviderSizeLimit(at))),
        ] {
            let blocked = Blocked::from(managed::Error::Prepare(issue));
            assert_eq!(
                serde_json::to_value(blocked)?,
                json!({"provider_size_limit":{"rule":7}})
            );
        }
        let host = Blocked::from(managed::Error::from(providers::Failure::BodyLimit));
        assert_eq!(serde_json::to_value(host)?, json!("host_size_limit"));
        Ok(())
    }

    #[test]
    fn checks_use_the_effective_source_even_when_disabling_dns() -> Result<(), Issue> {
        use crate::kernel::state::{AcceptedText, EffectiveDns};
        let mut core = CoreData::new();
        core.set_started_at(Some(std::time::Instant::now()));
        core.set_last_port(Some(12345));
        core.set_last_secret("private-token".to_owned());
        core.set_last_config_path(Some("local".to_owned()));
        let base = "# no overlay\r\nmode: rule\r\n";
        let effective = "mode: rule\ndns: {enable: false}\nx-origin: custom\n";
        let projected = "mode: rule\ndns: {enable: false}\n";
        for overlay in [true, false] {
            let mut accepted = AcceptedText::new(base);
            accepted.dns_input = Some(effective.to_owned());
            accepted.projection = Some(projected.to_owned());
            let dns = EffectiveDns {
                overlay,
                ..EffectiveDns::default()
            };
            core.record_applied(
                Some(accepted),
                None,
                zephyr_kernel::RenderReport::default(),
                dns,
            );
            let snapshot = Snapshot::capture(&core, Base::capture(&core)?)?;
            assert_eq!(snapshot.text.base(), base);
            assert_eq!(snapshot.text.delivered(), projected);
            assert_eq!(core.confirmed_runtime_config(), Some(base));
            core.mark_runtime_reload_unconfirmed();
            assert!(core.applied().is_none());
            let request = snapshot.request(PathBuf::from("home"))?;
            assert_eq!(request.input.source.as_ref(), effective);
            core.set_started_at(Some(
                core.started_at().ok_or(Issue::Stale)? + std::time::Duration::from_secs(1),
            ));
        }
        Ok(())
    }

    #[test]
    fn check_snapshots_do_not_grant_permissions_or_allow_activation() -> Result<(), Issue> {
        let mut core = CoreData::new();
        assert!(Snapshot::capture(&core, Base::capture(&core)?).is_err());
        core.set_started_at(Some(std::time::Instant::now()));
        core.set_last_port(Some(12345));
        core.set_last_secret("private-token".to_owned());
        core.set_last_config_path(Some("local".to_owned()));
        core.set_confirmed_runtime_config(Some("rules: ['MATCH,DIRECT']".to_owned()));
        let base = Base::capture(&core)?;
        let current = Snapshot::capture(&core, base)?.request(PathBuf::from("home"))?;
        assert!(current.files.is_empty() && current.private_urls.is_empty());
        assert!(current.build.is_none() && current.input.approved_native_revision.is_none());
        assert_eq!(current.require(&current), Err(Issue::CheckOnly));
        core.set_confirmed_runtime_config(Some("rules: ['MATCH,REJECT']".to_owned()));
        assert_eq!(Snapshot::capture(&core, base).err(), Some(Issue::Stale));
        Ok(())
    }
}
