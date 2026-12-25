//! A stable native exit can only restart its own sealed image. Observation
//! failures are exclusively owned by the transition's observation task.
use super::{
    native::check_listeners,
    network,
    recovery::{ClaimedRollback, Failure, NativeBinding, NativeHost, NativeRun, Rollback},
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
        let ticket = store
            .retry(exit.kind, RetryRole::Primary, previous.run)
            .map_err(|_error| Failure::Frozen)?
            .ok();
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
        if store.read().map_err(|_error| Failure::Frozen)? != self.expected || !active() {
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
        host: &mut impl NativeHost,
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
        host: &mut impl NativeHost,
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
            supervisor.start_native(material.checked, material.binding, owner, snapshot, host)
        });
        if host.stopping() {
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
