//! Shared, single-use file receipt for ordinary rollback and promotion.
#[cfg(target_os = "linux")]
use super::anonymous::Trial;
#[cfg(not(target_os = "linux"))]
use super::missing::Trial;
use super::BundledLaunch;
use crate::{invalid, ProviderFile};
use sha2::{Digest as _, Sha256};
use std::{
    io,
    sync::{Arc, Mutex, MutexGuard},
};

enum State {
    Staged(Staged),
    Publishing,
    Pinned(ProviderFile),
    Trial(Staged),
    Retired,
}

struct Staged {
    file: Trial,
    // A same-kernel trial shares the fallback's pin, never a second
    // deny-delete handle. Only promotion may retire that exact file.
    previous: Option<BundledRunFile>,
}

/// The handoff owner retains this receipt even if startup fails after
/// installing the file but before returning a live process.
#[derive(Clone)]
pub struct BundledRunFile {
    launch: Arc<BundledLaunch>,
    state: Arc<Mutex<State>>,
}

fn pin(
    launch: &BundledLaunch,
    delivered: &[u8],
    active: &dyn Fn() -> bool,
) -> io::Result<ProviderFile> {
    let paths = launch.paths();
    let file = ProviderFile::verify(
        &paths.home,
        super::name(&paths.rendered)?,
        Sha256::digest(delivered).into(),
        active,
    )?;
    file.require_private()?;
    Ok(file)
}

impl BundledRunFile {
    /// Prepare the file-only remainder of a committed promotion. The caller
    /// verifies the device pair before supplying a predecessor and must still
    /// own the publishing journal and configuration writer at completion.
    pub fn resume_publication(
        launch: Arc<BundledLaunch>,
        target: &super::BundledReplay<'_>,
        previous: Option<&super::BundledReplay<'_>>,
        active: &dyn Fn() -> bool,
    ) -> io::Result<impl FnOnce() -> io::Result<()>> {
        launch.confirm()?;
        let source = target.source();
        let delivered = Arc::from(source.delivered);
        let file = match Self::bind(Arc::clone(&launch), &delivered, active) {
            Ok(file) => file,
            Err(error) => {
                let Some(old) = previous.map(super::BundledReplay::source) else {
                    return Err(error);
                };
                if old.original != source.original || old.profile != source.profile || !active() {
                    return Err(invalid());
                }
                let previous = Self::bind(Arc::clone(&launch), &Arc::from(old.delivered), active)?;
                previous.replacement(launch, &delivered)?
            }
        };
        let publish = file.staged()?;
        if publish {
            file.install(&delivered, active, true)?;
        }
        file.confirm()?;
        if !active() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        Ok(move || {
            file.launch.confirm()?;
            file.confirm()?;
            if publish {
                file.publish_after_promotion()?;
            }
            Ok(())
        })
    }

    pub(super) fn bind(
        launch: Arc<BundledLaunch>,
        delivered: &Arc<[u8]>,
        active: &dyn Fn() -> bool,
    ) -> io::Result<Self> {
        let state = match pin(&launch, delivered, active) {
            Ok(file) => State::Pinned(file),
            Err(error) if error.kind() == io::ErrorKind::NotFound => State::Staged(Staged {
                file: Trial::new(&launch.installed.home, Arc::clone(delivered))?,
                previous: None,
            }),
            Err(error) => return Err(error),
        };
        Ok(Self {
            launch,
            state: Arc::new(Mutex::new(state)),
        })
    }

    pub(super) fn replacement(
        &self,
        launch: Arc<BundledLaunch>,
        delivered: &Arc<[u8]>,
    ) -> io::Result<Self> {
        if self.launch.paths() != launch.paths()
            || self.launch.identity() != launch.identity()
            || !matches!(*self.state()?, State::Pinned(_))
        {
            return Err(invalid());
        }
        self.confirm()?;
        let staged = Staged {
            file: Trial::new(&launch.installed.home, Arc::clone(delivered))?,
            previous: Some(self.clone()),
        };
        Ok(Self {
            launch,
            state: Arc::new(Mutex::new(State::Staged(staged))),
        })
    }

    fn state(&self) -> io::Result<MutexGuard<'_, State>> {
        self.state.lock().map_err(|_lock| invalid())
    }

    pub(super) fn confirm(&self) -> io::Result<()> {
        let paths = self.launch.paths();
        match &*self.state()? {
            State::Pinned(file) => {
                file.require_private()?;
                ProviderFile::confirm_batch(std::slice::from_ref(file), &paths.home)
            }
            State::Staged(staged) | State::Trial(staged) => {
                staged.file.confirm()?;
                if let Some(previous) = &staged.previous {
                    return previous.confirm();
                }
                match paths.rendered.symlink_metadata() {
                    Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
                    _ => Err(invalid()),
                }
            }
            State::Publishing | State::Retired => Err(invalid()),
        }
    }

    pub(super) fn staged(&self) -> io::Result<bool> {
        Ok(matches!(*self.state()?, State::Staged(_)))
    }

    pub(super) fn installed(&self) -> io::Result<bool> {
        Ok(matches!(*self.state()?, State::Pinned(_) | State::Trial(_)))
    }

    pub(super) fn install(
        &self,
        delivered: &[u8],
        active: &dyn Fn() -> bool,
        trial: bool,
    ) -> io::Result<()> {
        if !active() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let mut state = self.state()?;
        if !trial && matches!(*state, State::Pinned(_)) {
            return Ok(());
        }
        let State::Staged(candidate) = &*state else {
            return Err(invalid());
        };
        if !trial && candidate.previous.is_some() {
            return Err(invalid());
        }
        let State::Staged(staged) = std::mem::replace(&mut *state, State::Publishing) else {
            return Err(invalid());
        };
        if trial {
            *state = State::Trial(staged);
            return Ok(());
        }
        // Never run the caller's cancellation callback under the receipt lock.
        drop(state);
        let installed = staged
            .file
            .publish(&self.launch.installed.home, &self.launch.paths().rendered)?;
        let pinned = pin(&self.launch, delivered, active)?;
        if !pinned.same_file(&installed)? {
            return Err(invalid());
        }
        let mut state = self.state()?;
        if !matches!(*state, State::Publishing) {
            return Err(invalid());
        }
        *state = State::Pinned(pinned);
        drop(state);
        Ok(())
    }

    /// A draft appearing during observation invalidates promotion.
    pub fn confirm_trial(&self) -> io::Result<()> {
        self.launch.confirm()?;
        if !matches!(*self.state()?, State::Trial(_)) {
            return Err(invalid());
        }
        self.confirm()
    }

    /// The process starts from the separate controller-only file. Publish
    /// only after durable promotion, before releasing the journal.
    pub fn publish_after_promotion(&self) -> io::Result<()> {
        let mut state = self.state()?;
        if !matches!(*state, State::Trial(_)) {
            return Err(invalid());
        }
        let State::Trial(trial) = std::mem::replace(&mut *state, State::Retired) else {
            return Err(invalid());
        };
        drop(state);
        self.launch.confirm()?;
        let paths = self.launch.paths();
        trial.file.confirm()?;
        if let Some(previous) = trial.previous {
            previous.retire()?;
        }
        trial
            .file
            .publish(&self.launch.installed.home, &paths.rendered)
            .map(drop)
    }

    /// Only after confirmed retirement, under the configuration writer.
    pub fn retire(&self) -> io::Result<()> {
        let mut state = self.state()?;
        match std::mem::replace(&mut *state, State::Retired) {
            State::Pinned(file) => {
                self.launch.confirm()?;
                file.retire_private(&self.launch.paths().home)
            }
            State::Staged(_) | State::Trial(_) => Ok(()),
            State::Publishing | State::Retired => Err(invalid()),
        }
    }
}
