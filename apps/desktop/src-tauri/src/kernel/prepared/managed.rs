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
    pub intent: Intent,
    pub sequence: u64,
    pub profile: String,
    pub source_revision: [u8; 32],
    pub selection_revision: u64,
    pub input: Arc<providers::Input>,
    pub home: PathBuf,
    pub files: BTreeSet<String>,
    pub private_urls: BTreeSet<String>,
    /// None selects the manifest pin. Never substitute the pin for a
    /// missing or corrupted explicit installation.
    pub build: Option<BuildReceipt>,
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

/// Only allowlisted categories, counts, ages and intent leave the backend.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Review {
    intent: Intent,
    retain: bool,
    stale_seconds: Vec<u64>,
    providers: usize,
    rule_sets: usize,
    dropped: usize,
    impacts: Vec<ImpactCode>,
    diagnostics: Vec<(Severity, DiagKind)>,
}

impl Review {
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
            retain: matches!(decision, providers::Decision::Retain(_)),
            stale_seconds,
            providers: audit.providers().len(),
            rule_sets: audit.manifest().len(),
            dropped: audit.paths().proxies.iter().filter(|p| p.is_none()).count(),
            impacts: impacts.iter().map(|v| v.code).collect(),
            diagnostics: diagnostics.iter().map(|v| (v.severity, v.kind)).collect(),
        }
    }
}

pub struct Operation {
    app: AppHandle,
    base: Base,
    ticket: Uuid,
    plan: Uuid,
    request: Arc<Request>,
    work: Work<PreparedChange, super::NativeDraft>,
}

impl Operation {
    /// Reserve synchronously before scheduling workers. New requests for
    /// this target supersede either a native draft or a managed preview.
    pub fn begin(app: &AppHandle, request: Arc<Request>) -> Result<Self, Issue> {
        let base = Base::read(app)?;
        let ticket = Uuid::new_v4();
        let plan = Uuid::new_v4();
        let work =
            app.state::<Previews>()
                .plans
                .begin_work(NATIVE, ticket.as_u128(), plan.as_u128())?;
        Ok(Self {
            app: app.clone(),
            base,
            ticket,
            plan,
            request,
            work,
        })
    }

    #[must_use]
    pub const fn ticket(&self) -> Uuid {
        self.ticket
    }

    pub async fn prepare(self, running: Option<&providers::Running>) -> Result<Ready, Error> {
        let store = self.app.state::<Previews>();
        let app = self.app.clone();
        let request = Arc::clone(&self.request);
        let prior = store.dependencies.probe_evidence();
        let active = self.work.observer();
        let base = self.base;
        let (policy, build) = tokio::task::spawn_blocking(move || -> Result<_, Error> {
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
            let root = install::root(&app).map_err(|_error| Issue::Unavailable)?;
            let installed = match &request.build {
                Some(receipt) => receipt.lookup(&root),
                None => VerifiedBuild::lookup(&root, NATIVE),
            }
            .map_err(|_error| Issue::Build)?
            .ok_or(Issue::MissingBuild)?;
            if installed.identity().kind != NATIVE {
                return Err(Issue::Build.into());
            }
            let probed = installed.probe_reusing(&active, prior).map_err(|_error| {
                if active() {
                    Issue::Probe
                } else {
                    Issue::Cancelled
                }
            })?;
            Ok((Arc::new(policy), probed))
        })
        .await
        .map_err(|_error| Issue::Unavailable)??;
        let identity = build.build.identity().clone();
        let decision = store
            .dependencies
            .preflight(
                policy,
                Arc::clone(&self.request.input),
                build,
                Arc::new(self.work.observer()),
                running.filter(|_| self.request.intent == Intent::Reapply),
            )
            .await
            .map_err(Error::Prepare)?;
        let review = Review::new(self.request.intent, &decision);
        let summary = Ready::new(self.plan, &identity, Some(review));
        self.base.require(Base::read(&self.app)?)?;
        let deadline = self
            .work
            .publish(PreparedChange {
                base: self.base,
                delivery: Delivery::Managed {
                    request: self.request,
                    decision,
                },
            })
            .map_err(Issue::from)?;
        store.expire(NATIVE, self.plan.as_u128(), deadline);
        Ok(summary)
    }
}
