//! A managed request is assembled by the backend from one authorized snapshot.
//! No IPC deserializer can supply permissions, a receipt, or a running identity.
use super::{
    install, providers, AppHandle, Base, Delivery, Issue, PreparedChange, Previews, Ready, Uuid,
    Work, NATIVE,
};
use serde::Serialize;
use std::{collections::BTreeSet, path::PathBuf, sync::Arc};
use tauri::Manager as _;
use zephyr_kernel::{
    render::{DiagKind, Severity},
    ImpactCode, RenderReport,
};
use zephyr_kernel_install::{BuildReceipt, VerifiedBuild};

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Intent {
    Activate,
    Reapply,
    Restart,
    Check,
}

/// Captured before beginning any I/O. The original profile revision and
/// effective injected source are independent. Include the intent sequence
/// so that returning to the same profile cannot resurrect a stale plan.
#[derive(PartialEq, Eq)]
pub struct Request {
    pub target: zephyr_kernel::KernelKind,
    pub intent: Intent,
    pub sequence: u64,
    pub profile: String,
    pub source_revision: [u8; 32],
    pub selection_revision: Option<[u8; 32]>,
    pub host_revision: Option<[u8; 32]>,
    pub preference: Option<providers::recovery::PreferenceCommit>,
    pub activation: Option<providers::recovery::ProfileEdit>,
    pub input: Arc<providers::Input>,
    pub home: PathBuf,
    pub files: BTreeSet<String>,
    pub private_urls: BTreeSet<String>,
    /// None selects the manifest pin. Never substitute the pin for a
    /// missing or corrupted explicit installation.
    pub build: Option<BuildReceipt>,
}

impl Request {
    /// Only a fresh, pinned switch can use the bundled process's live choices
    /// to cross into the service. Restarts can also carry a selection stamp.
    pub(super) fn device_switch(&self) -> bool {
        self.intent == Intent::Activate
            && self.target == NATIVE
            && self.activation.is_none()
            && self.build.is_none()
            && self.input.launch.elevated
            && self.input.speed.is_none()
            && matches!(&self.input.selections, providers::Selections::Bundled(live)
                if self.selection_revision == Some(live.revision()))
    }

    pub(super) fn require(&self, current: &Self) -> Result<(), Issue> {
        if self.intent == Intent::Check {
            return Err(Issue::CheckOnly);
        }
        if self != current {
            return Err(Issue::Stale);
        }
        Ok(())
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    State(Issue),
    Prepare(providers::Issue),
}

impl From<Issue> for Error {
    fn from(issue: Issue) -> Self {
        Self::State(issue)
    }
}

impl From<providers::Failure> for Error {
    fn from(failure: providers::Failure) -> Self {
        Self::Prepare(providers::Issue::Fetch(failure))
    }
}

#[derive(Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum Defaults {
    Unchecked,
    Compared {
        same: usize,
        changed: usize,
        missing: usize,
        unchecked: usize,
    },
}

/// Only allowlisted categories, counts, ages and intent leave the backend.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Review {
    intent: Intent,
    retain: bool,
    selector_defaults: Defaults,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    probe_slots: Vec<usize>,
    stale_seconds: Vec<u64>,
    providers: usize,
    unused_providers: Vec<usize>,
    repeated_members: usize,
    rule_sets: usize,
    dropped: usize,
    impacts: Vec<ImpactCode>,
    diagnostics: Vec<(Severity, DiagKind)>,
    /// The fallback's UDP is rejected because its target only carries TCP.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    udp_rejected: bool,
}

impl Review {
    pub(super) const fn counts(&self) -> super::diagnostics::Counts {
        super::diagnostics::Counts {
            dropped: self.dropped,
            impacts: self.impacts.len(),
            stale: self.stale_seconds.len(),
            retained: self.retain,
        }
    }

    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    pub(super) fn activation_blocker(&self) -> Option<super::check::Blocked> {
        use super::check::Blocked;
        if !matches!(self.intent, Intent::Activate | Intent::Restart) {
            return Some(Issue::CheckOnly.into());
        }
        (self.retain
            || self.dropped > 0
            || !self.stale_seconds.is_empty()
            || !self.impacts.is_empty())
        .then_some(Blocked::ProfileLoss {
            dropped: self.dropped,
            stale: self.stale_seconds.len(),
            impacts: self.impacts.len(),
            retain: self.retain,
        })
    }

    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    const fn routed(intent: Intent, count: usize, changed: usize) -> Self {
        Self {
            intent,
            retain: false,
            probe_slots: Vec::new(),
            selector_defaults: Defaults::Compared {
                same: count.saturating_sub(changed),
                changed,
                missing: 0,
                unchecked: 0,
            },
            stale_seconds: Vec::new(),
            providers: 0,
            unused_providers: Vec::new(),
            repeated_members: 0,
            rule_sets: 0,
            dropped: 0,
            impacts: Vec::new(),
            diagnostics: Vec::new(),
            udp_rejected: false,
        }
    }

    fn new(intent: Intent, decision: &providers::Decision) -> Self {
        let (audit, stale_seconds) = match decision {
            providers::Decision::CheckPassed(candidate) => (
                candidate.audited(),
                candidate
                    .stale_ages()
                    .iter()
                    .map(std::time::Duration::as_secs)
                    .collect(),
            ),
            providers::Decision::Retain(keep) => (keep.audited(), Vec::new()),
        };
        let RenderReport {
            diagnostics,
            impacts,
        } = audit.report();
        Self {
            intent,
            selector_defaults: Defaults::Unchecked,
            probe_slots: Vec::new(),
            retain: matches!(decision, providers::Decision::Retain(_)),
            stale_seconds,
            providers: audit.providers().len(),
            unused_providers: audit.paths().unused_providers.clone(),
            repeated_members: audit.paths().repeated.len(),
            rule_sets: audit.manifest().len(),
            dropped: audit.paths().proxies.iter().filter(|p| p.is_none()).count(),
            impacts: impacts.iter().map(|v| v.code).collect(),
            diagnostics: diagnostics.iter().map(|v| (v.severity, v.kind)).collect(),
            udp_rejected: diagnostics
                .iter()
                .any(|v| v.message == zephyr_kernel::render::UDP_FALLBACK_REJECTED),
        }
    }
}

pub struct Operation {
    app: AppHandle,
    pub(super) base: Base,
    ticket: Uuid,
    pub(super) plan: Uuid,
    pub(super) work: Work<PreparedChange, super::NativeDraft>,
}

impl Operation {
    /// Reserve synchronously before scheduling workers. New requests for
    /// this target supersede either a native draft or a managed preview.
    pub(super) fn begin(
        app: &AppHandle,
        expected: Option<&crate::kernel::commands::ExpectedRun>,
    ) -> Result<Self, Issue> {
        Self::reserve(app, expected, false)
    }

    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    pub(super) fn background(app: &AppHandle) -> Result<Self, Issue> {
        Self::reserve(app, None, true)
    }

    fn reserve(
        app: &AppHandle,
        expected: Option<&crate::kernel::commands::ExpectedRun>,
        background: bool,
    ) -> Result<Self, Issue> {
        super::native::startup::require_network(app).map_err(|_guard| Issue::Unconfirmed)?;
        let base = Base::read(app)?;
        if expected.is_some_and(|seen| base.run.is_none_or(|run| !seen.matches(run))) {
            return Err(Issue::Stale);
        }
        let ticket = Uuid::new_v4();
        let plan = Uuid::new_v4();
        let store = app.state::<Previews>();
        let work = if background {
            store
                .plans
                .begin_background(NATIVE, ticket.as_u128(), plan.as_u128())?
        } else {
            store
                .plans
                .begin_work(NATIVE, ticket.as_u128(), plan.as_u128())?
        };
        Ok(Self {
            app: app.clone(),
            base,
            ticket,
            plan,
            work,
        })
    }

    #[must_use]
    pub const fn ticket(&self) -> Uuid {
        self.ticket
    }

    #[cfg(target_os = "linux")]
    pub(super) async fn reselect(self, group: usize, member: usize) -> Result<Ready, Issue> {
        let app = self.app.clone();
        let active = self.work.observer();
        let base = self.base;
        let selection = super::worker(move || {
            super::reselect::Plan::prepare(&app, base, group, member, &active)
        })
        .await?;
        let review = Review::routed(
            Intent::Restart,
            selection.candidate.document().choices().len(),
            1,
        );
        let summary = Ready::new(
            self.plan,
            selection.candidate.receipt().identity(),
            Some(review),
        );
        base.require(Base::read(&self.app)?)?;
        let deadline = self.work.publish(PreparedChange {
            base,
            delivery: Delivery::Reselect(Box::new(selection)),
        })?;
        self.app
            .state::<Previews>()
            .expire(NATIVE, self.plan.as_u128(), deadline);
        Ok(summary)
    }

    /// Only an explicit activation may acquire a missing pin. A successful
    /// shared transfer is never a build receipt or a profile authorization.
    async fn build(&self, proposal: Request) -> Result<(VerifiedBuild, Request), Issue> {
        let target = proposal.target;
        let root = install::root(&self.app).map_err(|_io| Issue::Unavailable)?;
        let active = self.work.observer();
        self.base.require(Base::read(&self.app)?)?;
        let directory = root.clone();
        #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
        let host = self.app.clone();
        let (installed, request) = super::worker(move || {
            let found = match &proposal.build {
                Some(build) => build.lookup(&directory),
                None => VerifiedBuild::lookup(&directory, target),
            }
            .map_err(|_io| Issue::Build)?;
            #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
            if found.is_none()
                && proposal.intent == Intent::Activate
                && proposal.build.is_none()
                && matches!(proposal.input.selections, providers::Selections::Profile(_))
            {
                super::profile::confirm(&host, &proposal)?;
            }
            Ok((found, proposal))
        })
        .await?;
        if let Some(build) = installed {
            return (build.identity().kind == target)
                .then_some((build, request))
                .ok_or(Issue::Build);
        }
        if request.intent != Intent::Activate || request.build.is_some() {
            return Err(Issue::MissingBuild);
        }
        let current = || active() && Base::read(&self.app).is_ok_and(|live| live == self.base);
        install::for_activation(&self.app, target, &current)
            .await
            .map_err(|_error| {
                if current() {
                    Issue::MissingBuild
                } else {
                    Issue::Cancelled
                }
            })?;
        self.base.require(Base::read(&self.app)?)?;
        super::worker(move || {
            VerifiedBuild::lookup(&root, target)
                .map_err(|_io| Issue::Build)?
                .map(|build| (build, request))
                .ok_or(Issue::MissingBuild)
        })
        .await
    }

    #[cfg(target_os = "linux")]
    async fn prepare_routed(self, proposed: Request) -> Result<Ready, Error> {
        use crate::kernel::supervisor::routed::{Candidate, Failure};
        let (build, request) = self.build(proposed).await?;
        let active = self.work.observer();
        let app = self.app.clone();
        let base = self.base;
        let (input, candidate) =
            tokio::task::spawn_blocking(move || -> Result<_, Issue> {
                if !active() {
                    return Err(Issue::Cancelled);
                }
                base.require(Base::read(&app)?)?;
                if !matches!(
                    request.intent,
                    Intent::Activate | Intent::Restart | Intent::Check
                ) || !request.files.is_empty()
                    || !request.private_urls.is_empty()
                    || request.input.approved_native_revision.is_some()
                    || request.input.launch != providers::Launch::default()
                {
                    return Err(Issue::Selection);
                }
                let speed = request.input.speed.as_ref().map(providers::Speed::proof);
                let (text, mixed, choices) = match &request.input.selections {
                    providers::Selections::Bundled(live)
                        if request.selection_revision == Some(live.revision()) =>
                    {
                        live.routed_input(speed.as_ref())
                    }
                    providers::Selections::Routed(prior)
                        if request.intent == Intent::Restart
                            && base.run.is_some()
                            && request.activation.is_none() =>
                    {
                        prior.refresh_input(&request.input.source, speed.as_ref())
                    }
                    providers::Selections::Profile(saved)
                        if base.run.is_some() == request.activation.is_some()
                            && request.intent != Intent::Restart
                            && request.selection_revision.is_none() =>
                    {
                        let pair = saved
                            .as_ref()
                            .map(|(group, member)| (group.as_deref(), member.as_str()));
                        zephyr_kernel::xray::render::profile_input(
                            &request.input.source,
                            speed.as_ref(),
                            pair,
                        )
                    }
                    providers::Selections::Profile(_)
                    | providers::Selections::Routed(_)
                    | providers::Selections::Managed(_)
                    | providers::Selections::Bundled(_) => None,
                }
                .ok_or(Issue::Selection)?;
                let candidate = Candidate::prepare(build, &text, mixed, &choices, &active)
                    .map_err(|failure| match failure {
                        Failure::Cancelled => Issue::Cancelled,
                        Failure::Endpoint => Issue::Occupied,
                        Failure::Probe => Issue::Probe,
                        Failure::Render(_)
                        | Failure::Check
                        | Failure::Readiness
                        | Failure::Launch => Issue::Check,
                        Failure::Changed => Issue::Stale,
                    })?;
                if let providers::Selections::Routed(prior) = &request.input.selections {
                    if !prior.retained_by(&candidate.document().static_paths()) {
                        return Err(Issue::Selection);
                    }
                }
                Ok((request, candidate))
            })
            .await
            .map_err(|_worker| Issue::Unavailable)??;
        self.base.require(Base::read(&self.app)?)?;
        let review = Review::routed(input.intent, candidate.document().choices().len(), 0);
        let summary = Ready::new(self.plan, candidate.receipt().identity(), Some(review));
        let deadline = self
            .work
            .publish(PreparedChange {
                base: self.base,
                delivery: Delivery::Routed {
                    request: Arc::new(input),
                    candidate: Box::new(candidate),
                },
            })
            .map_err(Issue::from)?;
        // All foreground plans supersede one another, including a Q7 draft.
        self.app
            .state::<Previews>()
            .expire(NATIVE, self.plan.as_u128(), deadline);
        Ok(summary)
    }

    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    async fn prepare_bundled(self, request: Request) -> Result<Ready, Error> {
        use crate::core_manager::{core::core_process::get_core_exe_path, resolve_app_paths};
        use crate::kernel::state::{AcceptedText, ProfileSource};
        use sha2::{Digest as _, Sha256};
        use zephyr_kernel_install::recovery::{BundledCheck, BundledLaunch, BundledSource};

        let active = self.work.observer();
        let app = self.app.clone();
        let base = self.base;
        let plan = self.plan;
        let (resolved_request, text, checked, dependencies) =
            tokio::task::spawn_blocking(move || -> Result<_, Error> {
                if !active() {
                    return Err(Issue::Cancelled.into());
                }
                base.require(Base::read(&app)?)?;
                let paths = resolve_app_paths(&app).map_err(|_paths| Issue::Unavailable)?;
                let exe = get_core_exe_path(&app).map_err(|_path| Issue::Unavailable)?;
                let launch = BundledLaunch::verify(&paths.core_dir, &exe, &[], &active)
                    .map_err(|_error| Issue::Build)?;
                let (original, _file) =
                    super::cold::read_profile(&paths.profiles_dir, &request.profile, &active)
                        .map_err(|_error| Issue::Read)?;
                if Sha256::digest(original.as_bytes()).as_slice() != request.source_revision {
                    return Err(Issue::Stale.into());
                }
                let mut text = AcceptedText::new(Arc::clone(&request.input.source));
                let dependencies = launch
                    .manifest(text.delivered().as_bytes(), &active)
                    .map_err(|_error| Issue::Check)?;
                let source = BundledSource {
                    profile: &request.profile,
                    context: plan.as_bytes(),
                    original: original.as_bytes(),
                    base: text.base(),
                    effective: text.effective(),
                    delivered: text.delivered().as_bytes(),
                };
                let checked = BundledCheck::prepare(
                    &paths.app_data_dir.join("kernels"),
                    Arc::new(launch),
                    &source,
                    &dependencies,
                    request
                        .input
                        .speed
                        .as_ref()
                        .map(providers::Speed::proof)
                        .as_ref(),
                    &active,
                )
                .map_err(|_error| {
                    if active() {
                        Issue::Check
                    } else {
                        Issue::Cancelled
                    }
                })?;
                text.profile = Some(Arc::new(ProfileSource {
                    name: request.profile.clone(),
                    original,
                }));
                Ok((request, Arc::new(text), checked, dependencies))
            })
            .await
            .map_err(|_worker| Issue::Unavailable)??;
        base.require(Base::read(&self.app)?)?;
        let identity = checked.launch().identity().clone();
        let count = dependencies.len();
        let deadline = self
            .work
            .publish(PreparedChange {
                base,
                delivery: Delivery::Bundled {
                    request: Arc::new(resolved_request),
                    text,
                    checked: Box::new(checked),
                    dependencies,
                },
            })
            .map_err(Issue::from)?;
        self.app
            .state::<Previews>()
            .expire(NATIVE, plan.as_u128(), deadline);
        let mut review = Review::routed(Intent::Activate, 0, 0);
        review.selector_defaults = Defaults::Unchecked;
        review.providers = count;
        Ok(Ready::new(plan, &identity, Some(review)))
    }
    pub async fn prepare(
        self,
        proposed: Request,
        running: Option<&providers::Running>,
    ) -> Result<Ready, Error> {
        #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
        if proposed.target == zephyr_kernel::KernelKind::Mihomo {
            return self.prepare_bundled(proposed).await;
        }
        #[cfg(target_os = "linux")]
        if proposed.target == zephyr_kernel::KernelKind::Xray {
            return self.prepare_routed(proposed).await;
        }
        if proposed.target != NATIVE {
            return Err(Issue::Build.into());
        }
        let (installed, request) = self.build(proposed).await?;
        let store = self.app.state::<Previews>();
        let app = self.app.clone();
        let prior = store.dependencies.probe_evidence();
        let active = self.work.observer();
        let base = self.base;
        let (policy, build, mut input) =
            tokio::task::spawn_blocking(move || -> Result<_, Error> {
                if !active() {
                    return Err(Issue::Cancelled.into());
                }
                base.require(Base::read(&app)?)?;
                let policy = providers::Policy::capture(
                    &app,
                    request.profile.clone(),
                    request.home.clone(),
                    request.files.clone(),
                    request.private_urls.clone(),
                )?;
                base.require(Base::read(&app)?)?;
                let probed = installed.probe_reusing(&active, prior).map_err(|_error| {
                    if active() {
                        Issue::Probe
                    } else {
                        Issue::Cancelled
                    }
                })?;
                Ok((Arc::new(policy), probed, request))
            })
            .await
            .map_err(|_error| Issue::Unavailable)??;
        let identity = build.build.identity().clone();
        let mut decision = store
            .dependencies
            .preflight(
                policy,
                Arc::clone(&input.input),
                build,
                Arc::new(self.work.observer()),
                running.filter(|_| input.intent == Intent::Reapply),
            )
            .await
            .map_err(Error::Prepare)?;
        let mut review = Review::new(input.intent, &decision);
        #[cfg(target_os = "linux")]
        if review.stale_seconds.is_empty()
            && super::comparison::current_primary(&self.app, self.base)
        {
            if let providers::Decision::CheckPassed(candidate) = &decision {
                let paths = candidate.audited().paths();
                review.probe_slots = paths
                    .proxies
                    .iter()
                    .enumerate()
                    .filter(|(i, location)| location.is_some() && !paths.providers.contains_key(i))
                    .map(|(i, _)| i)
                    .collect();
            }
        }
        if input.intent == Intent::Check {
            self.base.require(Base::read(&self.app)?)?;
            let still_current = self.work.observer();
            if !still_current() {
                return Err(Issue::Cancelled.into());
            }
            // Observe after lengthy preparation, without modifying the checked
            // candidate or treating source names as restoration credentials.
            #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
            let live = super::check::read_selectors(
                &self.app,
                self.base,
                &still_current,
                input.input.controller_port,
                &input.input.secret,
            )
            .await;
            #[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
            let live: Option<Vec<u8>> = None;
            self.base.require(Base::read(&self.app)?)?;
            let (returned, compared) = tokio::task::spawn_blocking(move || {
                let audit = match &decision {
                    providers::Decision::CheckPassed(candidate) => candidate.audited(),
                    providers::Decision::Retain(keep) => keep.audited(),
                };
                let comparison = live
                    .as_deref()
                    .and_then(|body| audit.compare_selectors(body));
                (decision, comparison)
            })
            .await
            .map_err(|_error| Issue::Unavailable)?;
            decision = returned;
            input.selection_revision = compared.as_ref().map(|v| v.revision);
            if let Some(summary) = compared {
                review.selector_defaults = Defaults::Compared {
                    same: summary.same,
                    changed: summary.changed,
                    missing: summary.missing,
                    unchecked: summary.unchecked,
                };
            }
        }
        let summary = Ready::new(self.plan, &identity, Some(review));
        self.base.require(Base::read(&self.app)?)?;
        let deadline = self
            .work
            .publish(PreparedChange {
                base: self.base,
                delivery: Delivery::Managed {
                    request: Arc::new(input),
                    decision,
                },
            })
            .map_err(Issue::from)?;
        store.expire(NATIVE, self.plan.as_u128(), deadline);
        Ok(summary)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    #[test]
    fn automatic_profile_start_requires_an_unqualified_activation() {
        let mut review = Review::routed(Intent::Activate, 1, 0);
        assert!(review.activation_blocker().is_none());
        let changes: [fn(&mut Review); 5] = [
            |r| r.intent = Intent::Check,
            |r| r.retain = true,
            |r| r.dropped = 1,
            |r| r.stale_seconds.push(0),
            |r| r.impacts.push(ImpactCode::SelectionLost),
        ];
        for change in changes {
            change(&mut review);
            let reason = review.activation_blocker().expect("unsafe launch");
            let value = serde_json::to_value(reason).unwrap();
            if review.intent == Intent::Activate {
                assert_eq!(
                    value,
                    serde_json::json!({"profile_loss": {
                        "dropped": review.dropped, "stale": review.stale_seconds.len(),
                        "impacts": review.impacts.len(), "retain": review.retain,
                    }})
                );
            } else {
                assert_eq!(value, serde_json::json!({"state":"check_only"}));
            }
            review = Review::routed(Intent::Activate, 1, 0);
        }
    }

    fn request(secret: &str) -> Request {
        Request {
            target: NATIVE,
            intent: Intent::Activate,
            sequence: 17,
            profile: "private-profile".to_owned(),
            source_revision: [5; 32],
            selection_revision: Some([4; 32]),
            host_revision: Some([3; 32]),
            preference: None,
            activation: None,
            input: Arc::new(providers::Input {
                source: "private-source".into(),
                controller_port: 19090,
                launch: providers::Launch::default(),
                secret: secret.to_owned(),
                approved_native_revision: None,
                speed: None,
                selections: providers::Selections::default(),
            }),
            home: PathBuf::from("private-home"),
            files: BTreeSet::from(["private-file".to_owned()]),
            private_urls: BTreeSet::from(["private-url".to_owned()]),
            build: None,
        }
    }

    #[test]
    fn admission_requires_the_exact_executable_intent() {
        let secret = crate::core_manager::core::core_process::generate_secret();
        let request = || request(&secret);
        let original = request();
        assert_eq!(original.require(&request()), Ok(()));
        let mut check = request();
        check.intent = Intent::Check;
        assert_eq!(check.require(&check), Err(Issue::CheckOnly));
        let changes: [fn(&mut Request); 13] = [
            |r| r.target = zephyr_kernel::KernelKind::Xray,
            |r| {
                r.activation = Some(providers::recovery::ProfileEdit {
                    previous: "before.yaml".to_owned(),
                    previous_host: [8; 32],
                });
            },
            |r| r.intent = Intent::Restart,
            |r| r.sequence += 1,
            |r| r.profile.push('2'),
            |r| r.source_revision = [6; 32],
            |r| r.selection_revision = None,
            |r| r.host_revision = None,
            |r| {
                r.preference = Some(providers::recovery::PreferenceCommit {
                    edit: zephyr_kernel::selection::PreferenceEdit::Override {
                        before: None,
                        after: Some(NATIVE),
                    },
                    after: [8; 32],
                });
            },
            |r| r.home.push("other"),
            |r| r.files.clear(),
            |r| r.private_urls.clear(),
            |r| {
                if let Some(input) = Arc::get_mut(&mut r.input) {
                    input.secret.push('2');
                }
            },
        ];
        for change in changes {
            let mut current = request();
            change(&mut current);
            assert_eq!(original.require(&current), Err(Issue::Stale));
        }
    }
}
