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

#[cfg(target_os = "linux")]
use crate::kernel::supervisor::bundled;

pub(super) struct Origin {
    base: Base,
    #[cfg(target_os = "linux")]
    bundled: Option<(bundled::Observation, Arc<RecoverySource>)>,
}

pub(super) struct Previous<'a> {
    pub origin: &'a Origin,
    pub snapshot: Option<Snapshot>,
    pub sealed: Option<SealedSnapshot>,
    pub check: FallbackCheck<'a>,
}

impl Origin {
    /// Before obtaining the installation writer or any lifecycle guards.
    pub fn prepare(
        app: &AppHandle,
        base: Base,
        root: &Path,
        key: &[u8; 32],
    ) -> Result<(Self, Option<SealedSnapshot>), Issue> {
        #[cfg(target_os = "linux")]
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
                        bundled: Some((observation, source)),
                    },
                    Some(sealed),
                ));
            }
        }
        #[cfg(not(target_os = "linux"))]
        let _ = (app, root, key);
        Ok((
            Self {
                base,
                #[cfg(target_os = "linux")]
                bundled: None,
            },
            None,
        ))
    }

    pub fn capture<'a, R: ForegroundRun>(
        &'a self,
        slot: &'a Mutex<CoreData>,
        stopping: &'a dyn Fn() -> bool,
        allowed: &'a dyn Fn(&R::Binding) -> io::Result<()>,
        journal: &Journal,
    ) -> Result<(SessionOwner<'a, R>, Option<Arc<RecoverySource>>), Failure> {
        #[cfg(target_os = "linux")]
        if let Some((observation, source)) = &self.bundled {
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
        #[cfg(target_os = "linux")]
        if let Some((observation, _)) = &self.bundled {
            let until = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
            if !tokio::runtime::Handle::current().block_on(observation.reconfirm(until)) {
                return Err(Issue::Stale);
            }
        }
        Ok(())
    }

    pub fn current(&self, state: &CoreData) -> Result<Option<Snapshot>, Issue> {
        self.base.require(Base::capture(state)?)?;
        #[cfg(target_os = "linux")]
        if let Some((observation, source)) = &self.bundled {
            return observation
                .verified()
                .current(state)
                .then_some(Some(source.snapshot))
                .ok_or(Issue::Stale);
        }
        let active = state.extension_session();
        if active.is_some() != self.base.run.is_some()
            || state.process().is_some() != active.is_some()
        {
            return Err(Issue::Unconfirmed);
        }
        Ok(active.map(|session| session.snapshot))
    }
}
