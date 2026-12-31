//! The same foreground evidence is required for managed and native targets.
//! Never infer an ordinary process from the absence of an extension journal.
use super::{AppHandle, Base, CoreData, Issue};
use crate::{
    core_manager::core::session::{ForegroundRun, RecoverySource, SessionOwner},
    kernel::supervisor::{recovery::Failure, retry::FallbackCheck},
};
use std::{
    io,
    path::Path,
    sync::{Arc, Mutex},
};
use zephyr_kernel::recovery::{Journal, Snapshot};
use zephyr_kernel_install::recovery::SealedSnapshot;

#[cfg(any(target_os = "linux", windows, target_os = "macos"))]
use crate::kernel::supervisor::{bundled, foreground};

#[cfg(any(target_os = "linux", windows, target_os = "macos"))]
enum Evidence {
    Ordinary(bundled::Observation, Arc<RecoverySource>),
    Managed(Box<foreground::Capture>, super::providers::Selections),
}

#[cfg(any(target_os = "linux", windows, target_os = "macos"))]
fn deadline() -> tokio::time::Instant {
    tokio::time::Instant::now() + std::time::Duration::from_secs(5)
}

pub(super) struct Origin {
    base: Base,
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    evidence: Option<Evidence>,
}

pub(super) struct Previous<'a> {
    pub origin: &'a Origin,
    pub snapshot: Option<Snapshot>,
    pub sealed: Option<SealedSnapshot>,
    pub check: FallbackCheck<'a>,
}

impl Origin {
    #[cfg(any(windows, target_os = "macos"))]
    pub(super) fn bundled(&self) -> Result<&bundled::Observation, Issue> {
        match &self.evidence {
            Some(Evidence::Ordinary(observation, _)) => Ok(observation),
            _ => Err(Issue::Unconfirmed),
        }
    }

    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    pub(super) fn refresh_selections(
        app: &AppHandle,
        base: Base,
    ) -> Result<super::providers::Selections, Issue> {
        use tauri::Manager as _;
        let slot = app.state::<super::CoreState>();
        let state = slot.0.lock().map_err(|_lock| Issue::Unavailable)?;
        base.require(Base::capture(&state)?)?;
        let capture = foreground::Capture::read(&state, base.network).ok_or(Issue::Stale)?;
        drop(state);
        capture.selections(deadline()).ok_or(Issue::Selection)
    }

    /// Before obtaining the installation writer or any lifecycle guards.
    pub fn prepare(
        app: &AppHandle,
        base: Base,
        root: &Path,
        key: &[u8; 32],
    ) -> Result<(Self, Option<SealedSnapshot>), Issue> {
        #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
        if base.run.is_some() {
            use tauri::Manager as _;
            let slot = app.state::<super::CoreState>();
            let state = slot.0.lock().map_err(|_lock| Issue::Unavailable)?;
            base.require(Base::capture(&state)?)?;
            if state.extension_session().is_none() {
                let capture = bundled::Capture::read(&state).ok_or_else(|| {
                    if state.profile_input().is_none() {
                        Issue::RebuildProfile
                    } else {
                        Issue::Unconfirmed
                    }
                })?;
                drop(state);
                let (observation, source, sealed) =
                    super::cold::ordinary(app, base, root, key, capture)?;
                return Ok((
                    Self {
                        base,
                        evidence: Some(Evidence::Ordinary(observation, source)),
                    },
                    Some(sealed),
                ));
            }
            if state.native_session().is_none() {
                let managed =
                    foreground::Capture::read(&state, base.network).ok_or(Issue::Stale)?;
                drop(state);
                let selections = managed.selections(deadline()).ok_or(Issue::Unconfirmed)?;
                return Ok((
                    Self {
                        base,
                        evidence: Some(Evidence::Managed(Box::new(managed), selections)),
                    },
                    None,
                ));
            }
        }
        #[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
        let _ = (app, root, key);
        Ok((
            Self {
                base,
                #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
                evidence: None,
            },
            None,
        ))
    }

    /// An executable switch away from the bundled primary needs the exact
    /// selection snapshot used by the target audit. No check-only comparison
    /// or unbound vector of names can authorize that switch.
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    pub fn require_selections(&self, request: &super::managed::Request) -> Result<(), Issue> {
        use super::providers::Selections;
        if request.intent == super::managed::Intent::Restart {
            return match &self.evidence {
                Some(Evidence::Managed(_, live)) if *live == request.input.selections => Ok(()),
                _ => Err(Issue::Stale),
            };
        }
        match (&self.evidence, &request.input.selections) {
            (Some(Evidence::Ordinary(live, _)), Selections::Bundled(expected)) => {
                if request.selection_revision != Some(expected.revision())
                    || live.selections(request.input.launch.elevated).as_ref()
                        != Some(expected.as_ref())
                {
                    return Err(Issue::Stale);
                }
            }
            (Some(Evidence::Ordinary(..)), _) | (_, Selections::Bundled(_)) => {
                return Err(Issue::Stale)
            }
            _ => (),
        }
        Ok(())
    }

    pub fn capture<'a, R: ForegroundRun>(
        &'a self,
        slot: &'a Mutex<CoreData>,
        stopping: &'a dyn Fn() -> bool,
        allowed: &'a dyn Fn(&R::Binding) -> io::Result<()>,
        journal: &Journal,
    ) -> Result<(SessionOwner<'a, R>, Option<Arc<RecoverySource>>), Failure> {
        #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
        if let Some(Evidence::Ordinary(observation, source)) = &self.evidence {
            if journal.active().is_some()
                || journal.resume() != zephyr_kernel::recovery::Resume::Normal
            {
                return Err(Failure::Frozen);
            }
            let host = SessionOwner::capture_bundled(
                slot,
                observation.verified(),
                source.snapshot,
                stopping,
                allowed,
            )
            .map_err(|_owner| Failure::Stale)?;
            return Ok((host, Some(Arc::clone(source))));
        }
        let replacing = journal
            .active()
            .and_then(zephyr_kernel::recovery::Transition::current)
            .filter(|_| self.base.run.is_some());
        let host =
            SessionOwner::capture_for(slot, self.base.instance, stopping, allowed, replacing)
                .map_err(|_owner| Failure::Stale)?;
        let fallback = host.stable(journal).map_err(|_old| Failure::Stale)?;
        Ok((host, fallback))
    }

    /// Compare the actual control state while holding mode ownership, but
    /// before entering the synchronous configuration section.
    pub fn reconfirm(&self) -> Result<(), Issue> {
        #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
        if let Some(evidence) = &self.evidence {
            let confirmed = match evidence {
                Evidence::Ordinary(observation, _) => {
                    tokio::runtime::Handle::current().block_on(observation.reconfirm(deadline()))
                }
                Evidence::Managed(capture, prior) => {
                    capture.selections(deadline()).as_ref() == Some(prior)
                }
            };
            if !confirmed {
                return Err(Issue::Stale);
            }
        }
        Ok(())
    }

    pub fn current(&self, state: &CoreData) -> Result<Option<Snapshot>, Issue> {
        self.base.require(Base::capture(state)?)?;
        #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
        if let Some(Evidence::Ordinary(observation, source)) = &self.evidence {
            return observation
                .verified()
                .current(state)
                .then_some(Some(source.snapshot))
                .ok_or(Issue::Stale);
        }
        #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
        if let Some(Evidence::Managed(capture, _)) = &self.evidence {
            return state
                .extension_session()
                .filter(|_| capture.current(state))
                .map(|session| Some(session.snapshot))
                .ok_or(Issue::Stale);
        }
        match (self.base.run, state.process(), state.extension_session()) {
            (None, None, None) => Ok(None),
            (Some(run), Some(child), Some(session))
                if session.owner.run == run
                    && run.durable().ok() == Some(session.snapshot.run)
                    && child.native_current(session.owner) =>
            {
                Ok(Some(session.snapshot))
            }
            _ => Err(Issue::Unconfirmed),
        }
    }
}
