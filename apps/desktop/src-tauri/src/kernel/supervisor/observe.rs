//! Stability belongs to a single checked process and delivery. A timer
//! cannot keep a child, its controller credentials or its build lease alive.
use super::{native::NativeObservation, ManagedChild, ProcessOwner};
use crate::core_manager::{
    core::session::{Mode, RecoveryAccess},
    CoreData,
};
#[cfg(any(target_os = "linux", windows, target_os = "macos"))]
use crate::kernel::control::ready::Start;
use std::{sync::Arc, time::Duration};
use tokio::time::{sleep, Instant};
use zephyr_kernel::recovery::{Change, Health, Observation, Snapshot};

enum Evidence {
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    Bundled(
        Box<(
            super::bundled::Observation,
            crate::kernel::providers::recovery::Binding,
            zephyr_kernel_install::recovery::BundledRunFile,
        )>,
    ),
    Native(NativeObservation),
    #[cfg(target_os = "linux")]
    Routed(std::sync::Weak<zephyr_kernel::xray::render::Audited>),
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    Managed {
        config: std::sync::Weak<zephyr_kernel::managed::AuditedConfig>,
        facts: zephyr_kernel::control::RuntimeFacts,
    },
}

impl Evidence {
    fn current(&self, child: &ManagedChild, owner: ProcessOwner) -> bool {
        match self {
            #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
            Self::Bundled(_) => child.bundled_current(owner.run),
            Self::Native(_) => child.native_current(owner),
            #[cfg(target_os = "linux")]
            Self::Routed(config) => config
                .upgrade()
                .is_some_and(|document| child.routed_current(owner, &document)),
            #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
            Self::Managed { config, .. } => config
                .upgrade()
                .is_some_and(|audit| child.managed_current(owner, &audit)),
        }
    }

    async fn healthy(&self, child: &ManagedChild, owner: ProcessOwner, deadline: Instant) -> bool {
        match self {
            #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
            Self::Bundled(proof) => proof.0.reconfirm(deadline).await,
            #[cfg(target_os = "linux")]
            Self::Routed(_) => child.sample_routed(owner, deadline).await,
            Self::Native(expected) => {
                child.confirm_native(owner, deadline).await == Some(*expected)
            }
            #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
            Self::Managed { config, facts } => {
                let Some(audit) = config.upgrade() else {
                    return false;
                };
                child.managed_current(owner, &audit)
                    && child.sample(&audit, Start::Spawn, deadline).await == Some(*facts)
            }
        }
    }
}

/// A read-only check for a published extension, independent of promotion.
/// Do not carry a process lease across the blocking authorization checks.
pub(crate) struct ExtensionWake {
    process: std::sync::Weak<std::sync::Mutex<super::Process>>,
    owner: ProcessOwner,
    snapshot: Snapshot,
    evidence: Evidence,
    access: Arc<RecoveryAccess>,
    network: u64,
}

impl ExtensionWake {
    pub(crate) fn capture(core: &CoreData, network: u64) -> Option<Self> {
        let session = core.extension_session()?;
        let evidence = match &session.mode {
            Mode::Native { evidence, .. } => Evidence::Native(*evidence),
            #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
            Mode::Managed { audited, .. } => Evidence::Managed {
                config: Arc::downgrade(audited),
                facts: core.runtime_facts(),
            },
            #[cfg(target_os = "linux")]
            Mode::Routed { document, .. } => Evidence::Routed(Arc::downgrade(document)),
        };
        let wake = Self {
            process: Arc::downgrade(&core.process()?.0),
            owner: session.owner,
            snapshot: session.snapshot,
            evidence,
            access: Arc::new(session.recovery_access()),
            network,
        };
        wake.current(core).then_some(wake)
    }

    pub(crate) fn current(&self, core: &CoreData) -> bool {
        super::network::awake_at(self.network)
            && !core.runtime_reload_unconfirmed()
            && self.owner.run.durable().ok() == Some(self.snapshot.run)
            && core.instance_revision() == self.owner.run.instance
            && core.extension_session().is_some_and(|session| {
                session.owner == self.owner && session.snapshot == self.snapshot
            })
            && core
                .process()
                .is_some_and(|child| self.process.ptr_eq(&Arc::downgrade(&child.0)))
    }

    pub(crate) fn access(&self) -> Arc<RecoveryAccess> {
        Arc::clone(&self.access)
    }

    pub(crate) async fn probe(&self, deadline: Instant) -> bool {
        let Some(child) = self.process.upgrade().map(ManagedChild) else {
            return false;
        };
        let current =
            || super::network::awake_at(self.network) && self.evidence.current(&child, self.owner);
        if !current() {
            return false;
        }
        let healthy = match &self.evidence {
            #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
            Evidence::Managed { config, facts } => {
                let Some(audit) = config.upgrade() else {
                    return false;
                };
                child.sample(&audit, Start::Resume, deadline).await == Some(*facts)
            }
            _ => self.evidence.healthy(&child, self.owner, deadline).await,
        };
        healthy && current()
    }
}

/// The observation timer must not prolong a retired process or its build lease.
/// Sleep and network changes invalidate the entire local observation.
pub struct StabilityWindow {
    process: std::sync::Weak<std::sync::Mutex<super::Process>>,
    owner: ProcessOwner,
    evidence: Evidence,
    change: Change,
    window: Observation,
    network: tokio::sync::watch::Receiver<super::network::Network>,
    last_check: std::time::SystemTime,
}

impl StabilityWindow {
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    pub(crate) fn bundled(
        live: &super::bundled::Restored,
        binding: crate::kernel::providers::recovery::Binding,
        file: zephyr_kernel_install::recovery::BundledRunFile,
    ) -> Option<Self> {
        Self::begin(
            &live.child,
            live.owner,
            live.snapshot,
            Evidence::Bundled(Box::new((live.observation.clone(), binding, file))),
        )
    }

    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    pub(crate) fn trial_file(&self) -> Option<&zephyr_kernel_install::recovery::BundledRunFile> {
        match &self.evidence {
            Evidence::Bundled(proof) => Some(&proof.2),
            #[cfg(not(target_os = "linux"))]
            Evidence::Native(_) | Evidence::Managed { .. } => None,
            #[cfg(target_os = "linux")]
            Evidence::Native(_) | Evidence::Routed(_) | Evidence::Managed { .. } => None,
        }
    }

    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    pub(crate) fn ordinary(
        &self,
    ) -> Option<(
        &super::bundled::Verified,
        &crate::kernel::providers::recovery::Binding,
    )> {
        match &self.evidence {
            Evidence::Bundled(proof) => Some((proof.0.verified(), &proof.1)),
            #[cfg(not(target_os = "linux"))]
            Evidence::Native(_) | Evidence::Managed { .. } => None,
            #[cfg(target_os = "linux")]
            Evidence::Native(_) | Evidence::Routed(_) | Evidence::Managed { .. } => None,
        }
    }

    #[must_use]
    pub fn native(live: &super::recovery::NativeRun) -> Option<Self> {
        Self::begin(
            &live.child,
            live.owner,
            live.snapshot,
            Evidence::Native(live.evidence),
        )
    }

    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    #[must_use]
    pub fn managed(live: &super::recovery::managed::ManagedRun) -> Option<Self> {
        Self::begin(
            &live.child,
            live.owner,
            live.snapshot,
            match &live.protocol {
                super::recovery::managed::Protocol::Clash { audited, .. } => Evidence::Managed {
                    config: Arc::downgrade(audited),
                    facts: live.facts,
                },
                #[cfg(target_os = "linux")]
                super::recovery::managed::Protocol::Routed(document) => {
                    Evidence::Routed(Arc::downgrade(document))
                }
            },
        )
    }

    fn begin(
        child: &ManagedChild,
        owner: ProcessOwner,
        target: Snapshot,
        evidence: Evidence,
    ) -> Option<Self> {
        let change = Change {
            operation: owner.operation,
            target,
        };
        if owner.run.durable().ok()? != target.run || !evidence.current(child, owner) {
            return None;
        }
        Some(Self {
            process: Arc::downgrade(&child.0),
            owner,
            evidence,
            change,
            window: Observation::new(change, std::time::Instant::now()),
            network: super::network::observe(),
            last_check: std::time::SystemTime::now(),
        })
    }

    #[must_use]
    pub const fn change(&self) -> Change {
        self.change
    }

    /// A sleep may elapse on the wall clock while monotonic time is paused.
    /// A delayed callback or clock correction cannot establish stable health.
    fn interrupted(&self) -> bool {
        self.network.borrow().sleeping
            || self.network.has_changed().unwrap_or(true)
            || !self
                .last_check
                .elapsed()
                .is_ok_and(|gap| gap <= Duration::from_secs(5))
    }

    pub(crate) fn restart_observation(&mut self) {
        let observed = *self.network.borrow_and_update();
        if observed.sleeping {
            return;
        }
        #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
        if let Evidence::Bundled(proof) = &mut self.evidence {
            proof.0.reset_network(observed.revision);
        }
        self.window = Observation::new(self.change, std::time::Instant::now());
        self.last_check = std::time::SystemTime::now();
    }

    #[must_use]
    pub(crate) fn evidence_current(&self) -> bool {
        !self.interrupted()
    }

    #[cfg(all(test, target_os = "linux"))]
    pub(super) fn fail_local_probes(&mut self) {
        let now = std::time::Instant::now();
        for (ms, result) in [(750, Health::Pending), (1500, Health::Restore)] {
            assert!(self.evidence_current());
            assert_eq!(
                self.window
                    .sample(self.change, now + Duration::from_millis(ms), false),
                Ok(result)
            );
        }
    }

    /// At most one probe in flight. A network notification drops the old
    /// future. Never add a timeout across sleep to the local failure count.
    pub async fn tick(&mut self) -> Option<Health> {
        let child = ManagedChild(self.process.upgrade()?);
        if self.interrupted() {
            self.restart_observation();
        }
        if self.network.borrow().sleeping {
            return Some(Health::Pending);
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        let status = tokio::select! {
            biased;
            changed = self.network.changed() => {
                changed.ok()?;
                self.restart_observation();
                return Some(Health::Pending);
            }
            healthy = self.evidence.healthy(&child, self.owner, deadline) => healthy,
        };
        if !self.evidence.current(&child, self.owner) {
            // An exited process still owns recovery. A live child that
            // advanced to another delivery belongs to its new observer.
            return child.try_wait().ok()?.map(|_| Health::Restore);
        }
        if self.interrupted() {
            self.restart_observation();
            return Some(Health::Pending);
        }
        self.last_check = std::time::SystemTime::now();
        self.window
            .sample(self.change, std::time::Instant::now(), status)
            .ok()
    }

    /// No lifecycle guard or strong process reference survives the timer.
    pub async fn wait(&mut self) -> Option<Health> {
        loop {
            sleep(Duration::from_millis(750)).await;
            match self.tick().await? {
                Health::Pending => (),
                decision @ (Health::Stable | Health::Restore) => return Some(decision),
            }
        }
    }

    /// On the blocking pool under lifecycle ownership, after rechecking the
    /// network revision. A newer handoff or stop takes precedence on disk.
    pub fn promote(
        &self,
        store: &mut zephyr_kernel_install::recovery::Store,
    ) -> std::io::Result<zephyr_kernel::recovery::Journal> {
        let current = store.read()?;
        if store.stop_requested()?
            || !self.evidence_current()
            || !self
                .process
                .upgrade()
                .is_some_and(|process| self.evidence.current(&ManagedChild(process), self.owner))
        {
            return Err(std::io::ErrorKind::Interrupted.into());
        }
        store.update(&current, |j| {
            #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
            if self.ordinary().is_some() {
                return j.promote_ordinary(&self.window, self.change.target);
            }
            j.promote(&self.window)
        })
    }
}
