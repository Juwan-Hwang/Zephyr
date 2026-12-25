//! A stable native exit can only restart its own sealed image. Observation
//! failures are exclusively owned by the transition's observation task.
use super::{
    native::check_listeners,
    network,
    recovery::{ClaimedRollback, Failure, NativeBinding, NativeRun, Rollback, SessionHost},
    ExitReport, ProcessOwner, ProcessRole, Supervisor,
};
use std::{collections::BTreeSet, net::SocketAddr, path::Path, time::Instant};
use zephyr_kernel::{
    recovery::{Journal, Resume, Snapshot, Stage},
    ExitClass, KernelKind, NativeTransport,
};
use zephyr_kernel_install::{
    recovery::{Retry, RetryRole, Store},
    CheckedConfig, NativeImage, VerifiedBuild,
};

impl ExitReport {
    /// A nonzero CLI status may report a rejected configuration, missing
    /// privileges or occupied port. Only retry an abrupt process death.
    #[must_use]
    pub fn abrupt_primary(&self) -> bool {
        !self.requested
            && self.kind == KernelKind::SingBox
            && self.owner.role == ProcessRole::Primary
            && self.class == ExitClass::Unknown
            && (self.code.is_none() || (cfg!(windows) && self.code.is_some_and(|c| c < 0)))
    }
}

pub struct NativeRetry {
    expected: Journal,
    previous: Snapshot,
    owner: ProcessOwner,
    ticket: Option<Retry>,
}

impl NativeRetry {
    /// A clean application exit persists a stop. An interrupted session must
    /// prove retirement and use the same durable limits as a live retry.
    /// Never treat a second call in this session as an application restart.
    pub fn startup(store: &Store, expected: Journal) -> Result<Self, Failure> {
        if expected.resume() != Resume::Normal
            || store.read().map_err(|_io| Failure::Frozen)? != expected
        {
            return Err(Failure::Stale);
        }
        let active = expected.active().ok_or(Failure::Stale)?;
        let previous = active.current().ok_or(Failure::Stale)?;
        let owner = ProcessOwner {
            operation: active.change.operation,
            ..ProcessOwner::primary(1)
        };
        if owner.run.durable().map_err(|_id| Failure::Frozen)?.session == previous.run.session {
            return Err(Failure::Stale);
        }
        Self::issue(store, expected, previous, owner)
    }

    /// Read the retry history without charging it. Release the writer before
    /// waiting for the due time or performing the full build check.
    pub fn schedule(store: &Store, exit: &ExitReport) -> Result<Self, Failure> {
        let expected = store.read().map_err(|_error| Failure::Frozen)?;
        let active = expected.active().ok_or(Failure::Stale)?;
        let previous = active.current().ok_or(Failure::Stale)?;
        if !exit.abrupt_primary()
            || expected.resume() != Resume::Normal
            || active.change.operation != exit.owner.operation
            || exit.owner.run.durable().ok() != Some(previous.run)
        {
            return Err(Failure::Stale);
        }
        let owner = ProcessOwner {
            operation: exit.owner.operation,
            ..ProcessOwner::primary(
                previous
                    .run
                    .instance
                    .checked_add(2)
                    .ok_or(Failure::Frozen)?,
            )
        };
        Self::issue(store, expected, previous, owner)
    }

    fn issue(
        store: &Store,
        expected: Journal,
        previous: Snapshot,
        owner: ProcessOwner,
    ) -> Result<Self, Failure> {
        store.require_retired().map_err(|_io| Failure::Frozen)?;
        let ticket = store
            .retry(KernelKind::SingBox, RetryRole::Primary, previous.run)
            .map_err(|_error| Failure::Frozen)?
            .ok();
        Ok(Self {
            expected,
            previous,
            owner,
            ticket,
        })
    }

    #[must_use]
    pub fn due(&self) -> Option<Instant> {
        self.ticket.as_ref().map(Retry::due)
    }

    pub fn prepare(
        self,
        store: Store,
        root: &Path,
        key: &[u8; 32],
        active: &dyn Fn() -> bool,
    ) -> Result<PreparedRetry, Failure> {
        let revision = network::revision();
        if store.read().map_err(|_error| Failure::Frozen)? != self.expected
            || store.stop_requested().map_err(|_io| Failure::Frozen)?
            || !active()
        {
            return Err(Failure::Stale);
        }
        let material = if self.ticket.is_some() {
            let image = NativeImage::open(&store, key, self.previous.id)
                .map_err(|_error| Failure::Frozen)?;
            drop(store);
            let binding: NativeBinding =
                serde_json::from_slice(image.context()).map_err(|_error| Failure::Frozen)?;
            let build =
                VerifiedBuild::open(root, KernelKind::SingBox).map_err(|_error| Failure::Frozen)?;
            let (source, checked) = image
                .recheck(build, active)
                .map_err(|_error| Failure::Frozen)?;
            if checked.native_revision() != Some(binding.source_revision) {
                return Err(Failure::Frozen);
            }
            let sockets = source
                .inspect()
                .map_err(|_error| Failure::Frozen)?
                .bindings()
                .clone();
            Some(Box::new(Material {
                checked,
                binding,
                sockets,
            }))
        } else {
            None
        };
        Ok(PreparedRetry {
            request: self,
            revision,
            material,
        })
    }
}

struct Material {
    checked: CheckedConfig,
    binding: NativeBinding,
    sockets: BTreeSet<(SocketAddr, NativeTransport)>,
}

pub struct PreparedRetry {
    request: NativeRetry,
    revision: u64,
    material: Option<Box<Material>>,
}

impl PreparedRetry {
    #[must_use]
    pub const fn previous(&self) -> Snapshot {
        self.request.previous
    }

    /// Revalidate under the short admission guard. Charge exactly one retry,
    /// or claim a single fallback if a stable run exhausted either budget.
    pub fn admit<'a>(
        self,
        store: &'a mut Store,
        supervisor: &'a Supervisor,
        host: &mut impl SessionHost,
    ) -> Result<AdmittedRetry<'a>, Failure> {
        let NativeRetry {
            expected,
            previous,
            owner,
            ticket,
        } = self.request;
        let transition = expected.active().ok_or(Failure::Stale)?;
        if store.read().map_err(|_error| Failure::Frozen)? != expected
            || network::revision() != self.revision
            || host.stopping()
        {
            return Err(Failure::Stale);
        }
        store.require_retired().map_err(|_io| Failure::Frozen)?;
        if store.stop_requested().map_err(|_io| Failure::Frozen)? {
            return Err(Failure::Stopped);
        }
        let action = match (ticket, self.material) {
            (Some(permit), Some(material)) => {
                host.authorize(&material.binding)
                    .map_err(|_error| Failure::Frozen)?;
                check_listeners(&material.sockets, None).map_err(|_error| Failure::Frozen)?;
                store.charge(permit).map_err(|_error| Failure::Frozen)?;
                Action::Restart {
                    store,
                    supervisor,
                    expected: Box::new(expected),
                    owner,
                    material,
                }
            }
            (None, None) if transition.stage == Stage::Stable => {
                let rollback = Rollback {
                    store,
                    supervisor,
                    expected: &expected,
                    owner,
                };
                Action::Restore(Box::new(rollback.claim(host, true)?))
            }
            (None, None) => {
                store
                    .update(&expected, |j| j.restart_failed(previous))
                    .map_err(|_error| Failure::Frozen)?;
                Action::Repair(*transition)
            }
            _ => return Err(Failure::Frozen),
        };
        Ok(AdmittedRetry(action))
    }
}

enum Action<'a> {
    Restart {
        store: &'a mut Store,
        supervisor: &'a Supervisor,
        expected: Box<Journal>,
        owner: ProcessOwner,
        material: Box<Material>,
    },
    Restore(Box<ClaimedRollback<'a>>),
    Repair(zephyr_kernel::recovery::Transition),
}

#[must_use]
pub struct AdmittedRetry<'a>(Action<'a>);

impl AdmittedRetry<'_> {
    pub fn launch(
        self,
        root: &Path,
        key: &[u8; 32],
        host: &mut impl SessionHost,
    ) -> Result<NativeRun, Failure> {
        let (store, supervisor, expected, owner, material) = match self.0 {
            Action::Restart {
                store,
                supervisor,
                expected,
                owner,
                material,
            } => (store, supervisor, expected, owner, material),
            Action::Restore(claimed) => return claimed.execute(root, key, host),
            Action::Repair(transition) => {
                host.retire(&transition).map_err(|_error| Failure::Frozen)?;
                return Err(Failure::RecoveryFailed);
            }
        };
        let transition = expected.active().ok_or(Failure::Frozen)?;
        let previous = transition.current().ok_or(Failure::Frozen)?;
        let snapshot = Snapshot {
            run: owner.run.durable().map_err(|_error| Failure::Frozen)?,
            ..previous
        };
        let result = host.retire(transition).and_then(|()| {
            if store.stop_requested()? {
                return Err(std::io::ErrorKind::Interrupted.into());
            }
            supervisor.start_native(material.checked, material.binding, owner, snapshot, host)
        });
        if host.stopping() || store.stop_requested().map_err(|_io| Failure::Frozen)? {
            store
                .update(&expected, Journal::stop)
                .map_err(|_error| Failure::Frozen)?;
            return Err(Failure::Stopped);
        }
        store
            .update(&expected, |j| match &result {
                Ok(live) => j.restarted(previous, live.snapshot),
                Err(_) => j.restart_failed(previous),
            })
            .map_err(|_error| Failure::Frozen)?;
        result.map_err(|_error| Failure::RecoveryFailed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use zephyr_kernel::recovery::{Change, Observation};
    use zephyr_kernel_install::recovery::SealedSnapshot;

    #[test]
    fn cold_recovery_needs_a_different_session_and_honors_a_late_stop(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let home = tempfile::tempdir()?;
        let mut store = Store::acquire(home.path())?;
        let mut run = ProcessOwner::primary(99).run.durable()?;
        run.session[0] ^= 1;
        let target = Snapshot { id: [7; 16], run };
        let change = Change {
            operation: 42,
            target,
        };
        let image = SealedSnapshot::seal(&[0; 32], target.id, vec![1])?;
        let pending = store.reserve(&Journal::default(), change, None, &[image])?;
        let applying = store.update(&pending, |j| j.apply(change, None))?;
        let watching = store.update(&applying, |j| j.verified(change))?;
        assert!(NativeRetry::startup(&store, watching.clone()).is_err());
        let now = Instant::now();
        let mut observation = Observation::new(change, now);
        observation.sample(change, now + Duration::from_secs(10), true)?;
        let stable = store.update(&watching, |j| j.promote(&observation))?;
        let retry = NativeRetry::startup(&store, stable.clone()).unwrap();
        assert!(retry.due().is_some());
        assert_eq!(retry.owner.operation, change.operation);
        assert_eq!(retry.previous, target);
        let verified = Snapshot {
            run: retry.owner.run.durable()?,
            ..target
        };
        let current = store.update(&stable, |j| j.restarted(target, verified))?;
        assert!(matches!(
            NativeRetry::startup(&store, stable),
            Err(Failure::Stale)
        ));
        assert!(matches!(
            NativeRetry::startup(&store, current),
            Err(Failure::Stale)
        ));
        Store::request_stop(home.path())?;
        assert!(matches!(
            retry.prepare(store, home.path(), &[0; 32], &|| true),
            Err(Failure::Stale)
        ));
        let (writer, stopped) = Store::startup(home.path())?.unwrap();
        assert!(matches!(
            NativeRetry::startup(&writer, stopped),
            Err(Failure::Stale)
        ));
        Ok(())
    }
}
