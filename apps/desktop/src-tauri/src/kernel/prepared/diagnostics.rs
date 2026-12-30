//! Ephemeral diagnostics. Never retain a request, a journal, or error text.
use super::{
    admission::{HandoffError, HandoffResult},
    check::{AuditLocation, Blocked},
    native::ActivationFailure,
    AppHandle, Base, Issue, KernelKind, Previews, Ready, Uuid,
};
use serde::Serialize;
use std::{collections::VecDeque, sync::Mutex, time::Instant};
use tauri::Manager as _;
use zephyr_kernel::{recovery::Change, ImpactCode};

const LIMIT: usize = 16;

#[derive(Clone, Copy, Serialize)]
pub(super) struct Counts {
    pub dropped: usize,
    pub impacts: usize,
    pub stale: usize,
    pub retained: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Phase {
    Prepare,
    Handoff,
    Verify,
    Recover,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Code {
    Pending,
    Ready,
    Observing,
    Stable,
    RolledBack,
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    Restored,
    Cancelled,
    Stale,
    Busy,
    Stopped,
    Build,
    Permission,
    Dependency,
    Incompatible,
    Check,
    Unavailable,
    StartFailed,
    VerificationFailed,
    RecoveryFailed,
    Frozen,
}

impl From<&Issue> for Code {
    fn from(issue: &Issue) -> Self {
        match issue {
            Issue::Cancelled => Self::Cancelled,
            Issue::Stale | Issue::Expired | Issue::Unconfirmed => Self::Stale,
            Issue::Busy | Issue::Occupied => Self::Busy,
            Issue::Privilege => Self::Permission,
            Issue::MissingBuild | Issue::Build => Self::Build,
            Issue::Unavailable => Self::Unavailable,
            Issue::Recovery => Self::Frozen,
            Issue::Read | Issue::Document(_) | Issue::Probe | Issue::Check => Self::Check,
            Issue::Selection | Issue::CheckOnly | Issue::RebuildProfile => Self::Incompatible,
        }
    }
}

impl From<&Blocked> for Code {
    fn from(reason: &Blocked) -> Self {
        match reason {
            Blocked::State(issue) => issue.into(),
            Blocked::MissingPermission => Self::Permission,
            Blocked::Dependency
            | Blocked::ProviderSizeLimit(_)
            | Blocked::HostSizeLimit
            | Blocked::CacheUnavailable
            | Blocked::RuleSet => Self::Dependency,
            Blocked::Source | Blocked::Translation => Self::Check,
            #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
            Blocked::ProfileLoss { .. } => Self::Incompatible,
            Blocked::UnsupportedTarget
            | Blocked::DnsEnhancedMode
            | Blocked::GroupExpansionLimit(_)
            | Blocked::RepeatedAutomaticMember(_)
            | Blocked::GroupUdpPolicy(_)
            | Blocked::AmbiguousMember(_)
            | Blocked::Protection
            | Blocked::Audit(_) => Self::Incompatible,
        }
    }
}

impl From<&ActivationFailure> for Code {
    fn from(error: &ActivationFailure) -> Self {
        match error {
            ActivationFailure::Blocked { reason } => reason.into(),
            ActivationFailure::Stopped => Self::Stopped,
            ActivationFailure::StartFailed => Self::StartFailed,
            ActivationFailure::RecoveryFailed => Self::RecoveryFailed,
            ActivationFailure::Frozen => Self::Frozen,
        }
    }
}

#[derive(Clone, Copy, Serialize)]
struct Step {
    phase: Phase,
    code: Code,
    ms: u64,
}

// This type, not the local view model, is the clipboard boundary. The only
// strings are compile-time constants. Do not serialize Ready or Change here.
#[derive(Serialize)]
struct Summary<'a> {
    version: &'static str,
    platform: &'static str,
    target: Option<KernelKind>,
    counts: Option<Counts>,
    impact: Option<ImpactCode>,
    steps: &'a [Step],
}

#[derive(Serialize)]
pub(crate) struct View {
    target: Option<KernelKind>,
    current: bool,
    undo: bool,
    counts: Option<Counts>,
    audit: Option<AuditLocation>,
    steps: Vec<Step>,
    preview: String,
}

struct Entry {
    plan: Uuid,
    change: Option<Change>,
    undo: bool,
    restored: Option<zephyr_kernel::recovery::Run>,
    target: Option<KernelKind>,
    counts: Option<Counts>,
    audit: Option<AuditLocation>,
    started: Instant,
    completed: Vec<Step>,
    pending: Option<Phase>,
}

impl Entry {
    fn new(plan: Uuid, target: Option<KernelKind>) -> Self {
        Self {
            plan,
            change: None,
            undo: false,
            restored: None,
            target,
            counts: None,
            audit: None,
            started: Instant::now(),
            completed: Vec::new(),
            pending: Some(Phase::Prepare),
        }
    }

    fn step(&self, phase: Phase, code: Code) -> Step {
        Step {
            phase,
            code,
            ms: u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX),
        }
    }

    fn finish(&mut self, code: Code) {
        if let Some(phase) = self.pending.take() {
            self.completed.push(self.step(phase, code));
        }
    }

    fn ready(&mut self, result: &Ready) {
        self.target = Some(result.kind);
        self.counts = result.managed.as_ref().map(super::managed::Review::counts);
        self.finish(Code::Ready);
    }

    fn submit(&mut self) -> bool {
        // Do not count the user's time reviewing a plan as handoff downtime.
        if self.pending.is_some()
            || !matches!(self.completed.last(), Some(step) if step.code == Code::Ready)
        {
            return false;
        }
        self.started = Instant::now();
        self.pending = Some(Phase::Handoff);
        true
    }

    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    fn recovering(&mut self) {
        if self.undo && self.pending == Some(Phase::Prepare) {
            self.finish(Code::Ready);
            self.pending = Some(Phase::Recover);
            self.started = Instant::now();
        }
    }

    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    fn end_undo(&mut self, outcome: &Result<super::RunRef, HandoffError>) {
        if !self.undo || self.pending.is_none() {
            return;
        }
        let code = match outcome {
            Ok(run) if self.pending == Some(Phase::Recover) => {
                // Never associate a failed claim or the retired generation
                // with this row. A user undo is not an observation event.
                self.restored = run.durable().ok();
                Code::Restored
            }
            Ok(_) => Code::Frozen,
            Err(HandoffError::Admission(super::managed::Error::State(issue))) => issue.into(),
            Err(HandoffError::Admission(super::managed::Error::Prepare(_))) => Code::Check,
            Err(HandoffError::Transition(failure)) => {
                Code::from(&ActivationFailure::from(HandoffError::Transition(*failure)))
            }
        };
        self.finish(code);
    }

    fn event(&mut self, code: Code) {
        let next = match (self.pending, code) {
            (Some(Phase::Handoff), Code::Observing) => Phase::Verify,
            (Some(Phase::Handoff), Code::StartFailed)
            | (Some(Phase::Verify), Code::VerificationFailed) => Phase::Recover,
            (Some(Phase::Verify), Code::Stable)
            | (Some(Phase::Recover), Code::RolledBack)
            | (Some(Phase::Verify | Phase::Recover), Code::StartFailed)
            | (Some(_), Code::RecoveryFailed | Code::Frozen | Code::Stopped | Code::Stale) => {
                self.finish(code);
                return;
            }
            _ => return,
        };
        self.finish(code);
        self.pending = Some(next);
        self.started = Instant::now();
    }

    fn view(&self, active: Option<zephyr_kernel::recovery::Run>) -> Result<View, Issue> {
        let mut steps = self.completed.clone();
        if let Some(phase) = self.pending {
            steps.push(self.step(phase, Code::Pending));
        }
        let preview = serde_json::to_string_pretty(&Summary {
            version: env!("CARGO_PKG_VERSION"),
            platform: std::env::consts::OS,
            target: self.target,
            counts: self.counts,
            impact: self.audit.map(|location| location.code),
            steps: &steps,
        })
        .map_err(|_json| Issue::Unavailable)?;
        Ok(View {
            current: active.is_some_and(|run| {
                self.restored == Some(run)
                    || self.change.is_some_and(|change| change.target.run == run)
            }),
            target: self.target,
            undo: self.undo,
            counts: self.counts,
            audit: self.audit,
            steps,
            preview,
        })
    }
}

#[derive(Default)]
pub(super) struct History(Mutex<VecDeque<Entry>>);

impl History {
    fn begin(&self, entry: Entry) {
        if let Ok(mut rows) = self.0.lock() {
            if rows.len() == LIMIT {
                let oldest = rows
                    .iter()
                    .rposition(|row| row.pending.is_none())
                    .unwrap_or(LIMIT - 1);
                rows.remove(oldest);
            }
            rows.push_front(entry);
        }
    }

    fn update(&self, matches: impl Fn(&Entry) -> bool, update: impl FnOnce(&mut Entry)) {
        if let Ok(mut rows) = self.0.lock() {
            if let Some(row) = rows.iter_mut().find(|row| matches(row)) {
                update(row);
            }
        }
    }

    fn event(&self, change: Change, code: Code) {
        self.update(|row| row.change == Some(change), |row| row.event(code));
    }
}

#[derive(Clone)]
pub(super) struct Trace {
    app: AppHandle,
    plan: Uuid,
}

impl Trace {
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    pub(super) fn begin_undo(app: &AppHandle) -> Self {
        let mut entry = Entry::new(Uuid::new_v4(), None);
        entry.undo = true;
        let trace = Self::resume(app, entry.plan);
        app.state::<Previews>().history.begin(entry);
        trace
    }

    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    pub(super) fn undo_target(&self, target: KernelKind) {
        self.update(|entry| entry.target = Some(target));
    }

    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    pub(super) const fn operation(&self) -> u64 {
        self.plan.as_u64_pair().0
    }

    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    pub(super) fn recovering(&self) {
        self.update(Entry::recovering);
    }

    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    pub(super) fn end_undo(&self, outcome: &Result<super::RunRef, HandoffError>) {
        self.update(|entry| entry.end_undo(outcome));
    }

    pub(super) fn begin(app: &AppHandle, plan: Uuid, target: Option<KernelKind>) -> Self {
        app.state::<Previews>()
            .history
            .begin(Entry::new(plan, target));
        Self::resume(app, plan)
    }

    pub(super) fn resume(app: &AppHandle, plan: Uuid) -> Self {
        Self {
            app: app.clone(),
            plan,
        }
    }

    fn update(&self, update: impl FnOnce(&mut Entry)) {
        self.app
            .state::<Previews>()
            .history
            .update(|row| row.plan == self.plan, update);
    }

    pub(super) fn ready(&self, ready: &Ready) {
        self.update(|entry| entry.ready(ready));
    }

    pub(super) fn prepared<'a, E>(&self, result: &'a Result<Ready, E>)
    where
        Code: From<&'a E>,
    {
        match result {
            Ok(ready) => self.ready(ready),
            Err(error) => self.blocked(error),
        }
    }

    pub(super) fn blocked<'a, E>(&self, error: &'a E)
    where
        Code: From<&'a E>,
    {
        self.update(|entry| {
            if entry.pending == Some(Phase::Prepare) || entry.submit() {
                entry.finish(error.into());
            }
        });
    }

    pub(super) fn audit(&self, error: &Blocked) {
        if let Blocked::Audit(location) = error {
            self.update(|entry| entry.audit = Some(*location));
        }
    }

    pub(super) fn deliver(
        &self,
        run: impl FnOnce() -> Result<HandoffResult, HandoffError>,
    ) -> Result<HandoffResult, ActivationFailure> {
        let mut owner = false;
        self.update(|entry| owner = entry.submit());
        let result = run().map_err(ActivationFailure::from);
        if owner {
            self.update(|entry| match &result {
                Ok(HandoffResult::Observing { .. }) => (), // The window owns completion.
                Ok(HandoffResult::RolledBack { .. }) => entry.event(Code::RolledBack),
                Err(error) => entry.finish(error.into()),
            });
        }
        result
    }
}

pub(super) fn admitted(app: &AppHandle, change: Change) {
    app.state::<Previews>().history.update(
        |row| {
            row.pending == Some(Phase::Handoff)
                && row.change.is_none()
                && row.plan.as_u64_pair().0 == change.operation
        },
        |row| row.change = Some(change),
    );
}

pub(super) fn event(app: &AppHandle, change: Change, code: Code) {
    app.state::<Previews>().history.event(change, code);
}

#[tauri::command]
#[allow(clippy::needless_pass_by_value)] // Tauri injects both handles by value.
pub(crate) fn kernel_diagnostics(
    window: tauri::WebviewWindow,
    app: AppHandle,
) -> Result<Vec<View>, Issue> {
    super::require_main(&window)?;
    let current = Base::read(&app)
        .ok()
        .and_then(|base| base.run)
        .and_then(|run| run.durable().ok());
    let store = app.state::<Previews>();
    let rows = store.history.0.lock().map_err(|_lock| Issue::Unavailable)?;
    rows.iter().map(|entry| entry.view(current)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use zephyr_kernel::recovery::{Run, Snapshot};

    fn change(instance: u64) -> Change {
        Change {
            operation: 712_366,
            target: Snapshot {
                id: [57; 16],
                run: Run {
                    session: [81; 16],
                    instance,
                    apply: 0,
                },
            },
        }
    }

    fn trial(target: Change) -> Entry {
        let mut row = Entry::new(Uuid::new_v4(), None);
        row.ready(&Ready {
            plan_id: "secret-plan".into(),
            kind: KernelKind::SingBox,
            version: "node-private https://key:pwd@hidden.example:4567/home/user/config 127.0.0.1"
                .into(),
            expires_in_seconds: 60,
            managed: None,
        });
        assert!(row.submit());
        row.change = Some(target);
        row.event(Code::Observing);
        row
    }

    #[test]
    fn observation_is_pending_until_verified_and_recovery_is_terminal() -> Result<(), Issue> {
        for outcome in [Code::RolledBack, Code::RecoveryFailed] {
            let mut row = trial(change(2));
            assert!(row.pending == Some(Phase::Verify));
            row.event(Code::VerificationFailed);
            row.event(Code::Stable);
            assert!(row.pending == Some(Phase::Recover));
            row.event(outcome);
            row.event(Code::Stable);
            row.event(Code::Frozen);
            assert!(row.pending.is_none());
            let view = row.view(None)?;
            assert!(view.steps.iter().map(|step| step.code).eq([
                Code::Ready,
                Code::Observing,
                Code::VerificationFailed,
                outcome,
            ]));
        }
        Ok(())
    }

    #[test]
    fn only_exact_generation_can_complete_a_trial_and_history_is_bounded() -> Result<(), Issue> {
        let history = History::default();
        history.begin(trial(change(1)));
        history.begin(trial(change(2)));
        history.event(change(1), Code::Stable);
        let mut stale = change(2);
        stale.target.id[0] = 42;
        history.event(stale, Code::Frozen);
        for _ in 0..LIMIT {
            let mut row = Entry::new(Uuid::new_v4(), None);
            row.finish(Code::Cancelled);
            history.begin(row);
        }
        let rows = history.0.into_inner().map_err(|_lock| Issue::Unavailable)?;
        assert_eq!(rows.len(), LIMIT);
        let row = rows
            .iter()
            .find(|item| item.change == Some(change(2)))
            .ok_or(Issue::Stale)?;
        assert!(row.pending == Some(Phase::Verify));
        assert!(!row.view(Some(change(1).target.run))?.current);
        assert!(row.view(Some(change(2).target.run))?.current);
        Ok(())
    }

    #[test]
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    fn undo_has_its_own_terminal_result_and_only_binds_a_successful_run() -> Result<(), Issue> {
        use crate::kernel::supervisor::recovery::Failure;
        let history = History::default();
        let original = change(4);
        let restored = super::super::RunRef::new(6, 0);
        let active = restored.durable().map_err(|_session| Issue::Check)?;
        history.begin(trial(original));
        history.event(original, Code::Stable);
        for outcome in [
            Err(HandoffError::Transition(Failure::RecoveryFailed)),
            Ok(restored),
        ] {
            let mut row = Entry::new(Uuid::new_v4(), Some(KernelKind::Mihomo));
            row.undo = true;
            row.recovering();
            row.end_undo(&outcome);
            row.end_undo(&Err(HandoffError::Transition(Failure::Frozen)));
            history.begin(row);
        }
        history.event(original, Code::VerificationFailed);
        let rows = history.0.into_inner().map_err(|_lock| Issue::Unavailable)?;
        let views = rows
            .iter()
            .map(|row| row.view(Some(active)))
            .collect::<Result<Vec<_>, _>>()?;
        let [success, failed, previous] = views.as_slice() else {
            return Err(Issue::Check);
        };
        assert!(success.current && success.undo && !failed.current && failed.undo);
        assert!(!previous.current && !previous.undo);
        for (view, code) in [(success, Code::Restored), (failed, Code::RecoveryFailed)] {
            assert!(view
                .steps
                .iter()
                .map(|s| (s.phase, s.code))
                .eq([(Phase::Prepare, Code::Ready), (Phase::Recover, code),]));
            assert!(!view.preview.contains(restored.session));
        }
        assert!(previous
            .steps
            .last()
            .is_some_and(|s| s.code == Code::Stable));
        Ok(())
    }

    #[test]
    fn local_audit_coordinates_are_not_in_the_clipboard_projection() -> Result<(), Issue> {
        use zephyr_kernel::managed::{AuditIssue, ProviderNode, RouteIssue};
        let code = ImpactCode::ProtectionLost;
        for issue in [
            AuditIssue::Route(RouteIssue { source: 0, code }),
            AuditIssue::Route(RouteIssue { source: 17, code }),
            AuditIssue::Provider(
                ProviderNode {
                    provider: 2,
                    member: 8,
                },
                code,
            ),
        ] {
            let mut row = Entry::new(Uuid::new_v4(), Some(KernelKind::Xray));
            row.audit = Some(issue.into());
            row.finish(Code::Incompatible);
            let view = row.view(None)?;
            let local = serde_json::to_value(&view).map_err(|_json| Issue::Check)?;
            assert_eq!(local["audit"], serde_json::json!(row.audit));
            assert!(local["audit"]["index"].is_number());
            let summary: serde_json::Value =
                serde_json::from_str(&view.preview).map_err(|_json| Issue::Check)?;
            assert_eq!(summary["impact"], "protection_lost");
            for forbidden in ["audit", "section", "index", "member", "proxy_provider"] {
                assert!(!view.preview.contains(forbidden));
            }
        }
        Ok(())
    }

    #[test]
    fn preview_is_a_closed_projection_without_identifiers_or_source_text() -> Result<(), Issue> {
        let row = trial(change(4));
        let view = row.view(Some(change(4).target.run))?;
        let summary: serde_json::Value =
            serde_json::from_str(&view.preview).map_err(|_json| Issue::Check)?;
        assert_eq!(
            summary,
            serde_json::json!({
                "version": env!("CARGO_PKG_VERSION"), "platform": std::env::consts::OS,
                "target": "sing-box", "counts": null, "impact": null, "steps": view.steps,
            })
        );
        let json = serde_json::to_string(&view).map_err(|_json| Issue::Check)?;
        for forbidden in [
            "node-private",
            "secret-plan",
            "127.0.0.1",
            "key:pwd",
            "hidden.example",
            "/home/",
            "712366",
            &row.plan.to_string(),
        ] {
            assert!(!json.contains(forbidden));
        }
        Ok(())
    }
}
