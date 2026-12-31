//! A stable primary exit can only restart its own sealed image. Observation
//! failures are exclusively owned by the transition's observation task.
#[cfg(any(target_os = "linux", windows, target_os = "macos"))]
use super::recovery::managed::ManagedRun;
use super::{
    native::check_listeners,
    network,
    recovery::{ClaimedRollback, Failure, NativeBinding, NativeRun, Rollback, SessionHost},
    ExitReport, ProcessOwner, ProcessRole, Supervisor,
};
#[cfg(any(target_os = "linux", windows, target_os = "macos"))]
use crate::core_manager::core::session::ManagedAccess;
use crate::core_manager::core::session::{
    ForegroundRun, RecoveryAccess, RecoveryFallback, RecoverySource, RecoverySources, SessionOwner,
};
#[cfg(any(target_os = "linux", windows, target_os = "macos"))]
use crate::kernel::providers::recovery::{Binding, Delivery, Saved};
use std::{collections::BTreeSet, net::SocketAddr, path::Path, time::Instant};
use zephyr_kernel::{
    recovery::{Journal, Resume, Snapshot, Stage},
    ExitClass, KernelKind, NativeTransport,
};
use zephyr_kernel_install::{
    recovery::{ExtensionImage, Retry, RetryRole, Store},
    AdmissionFiles, CheckedConfig, NativeImage, VerifiedBuild,
};

impl ExitReport {
    /// A nonzero CLI status may report a rejected configuration, missing
    /// privileges or occupied port. Only retry an abrupt process death.
    #[must_use]
    pub fn abrupt_primary(&self) -> bool {
        !self.requested
            && matches!(self.kind, KernelKind::SingBox | KernelKind::Xray)
            && self.owner.role == ProcessRole::Primary
            && self.class == ExitClass::Unknown
            && (self.code.is_none() || (cfg!(windows) && self.code.is_some_and(|c| c < 0)))
    }
}

/// The published policy travels with the prepared replay. Only the
/// authenticated fallback may need a different installation receipt.
pub(crate) enum Restart {
    Native(Box<PreparedRetry>),
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    Managed(Box<PreparedRetry<Binding, Delivery>>, ManagedAccess),
}

impl Restart {
    /// A large offline self-check can outlive the debit window. A new ticket
    /// must be for the same retired process and the same undisturbed journal.
    /// Wait out its own backoff without a writer or lifecycle lock.
    fn after_check(mut self, root: &Path, active: &dyn Fn() -> bool) -> Result<Self, Failure> {
        let (request, revision) = match &mut self {
            Self::Native(plan) => (&mut plan.request, plan.revision),
            #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
            Self::Managed(plan, _) => (&mut plan.request, plan.revision),
        };
        let Purpose::Restart(kind, permit) = &request.purpose else {
            return Ok(self);
        };
        let kind = *kind;
        if permit.due().elapsed() >= std::time::Duration::from_secs(20) {
            let writer = Store::existing(root)
                .map_err(|_io| Failure::Frozen)?
                .ok_or(Failure::Stale)?;
            if request.require(&writer, active)? != revision {
                return Err(Failure::Stale);
            }
            writer.require_retired().map_err(|_io| Failure::Frozen)?;
            let permit = writer
                .retry(kind, RetryRole::Primary, request.previous.run)
                .map_err(|_io| Failure::Frozen)?
                .map_err(|_limit| Failure::Stale)?;
            drop(writer);
            std::thread::sleep(permit.due().saturating_duration_since(Instant::now()));
            if !active() || !network::awake_at(revision) {
                return Err(Failure::Stale);
            }
            request.purpose = Purpose::Restart(kind, permit);
        }
        Ok(self)
    }

    pub(crate) fn previous(&self) -> Snapshot {
        match self {
            Self::Native(plan) => plan.previous(),
            #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
            Self::Managed(plan, _) => plan.previous(),
        }
    }
}

pub struct RetryRequest {
    expected: Journal,
    previous: Snapshot,
    owner: ProcessOwner,
    purpose: Purpose,
    // A cold restart authenticates the family before choosing a budget.
    // Retain the pinned image across backoff rather than decrypting twice.
    cold: Option<Box<ColdImage>>,
}

struct ColdImage {
    snapshot: Snapshot,
    file: AdmissionFiles,
    delivery: Archived,
}

enum Archived {
    Native(NativeImage),
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    Managed(Box<Saved>),
}

impl ColdImage {
    fn open(store: &Store, key: &[u8; 32], snapshot: Snapshot) -> Result<Self, Failure> {
        let file = store
            .hold_snapshot(snapshot.id)
            .map_err(|_io| Failure::Frozen)?;
        let delivery =
            match ExtensionImage::open(store, key, snapshot.id).map_err(|_io| Failure::Frozen)? {
                ExtensionImage::Native(image) => Archived::Native(image),
                #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
                ExtensionImage::Managed(image) => Archived::Managed(Box::new(
                    Saved::from_image(image).map_err(|_io| Failure::Frozen)?,
                )),
                #[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
                ExtensionImage::Managed(_) => return Err(Failure::Frozen),
            };
        Ok(Self {
            snapshot,
            file,
            delivery,
        })
    }

    fn kind(&self) -> KernelKind {
        match &self.delivery {
            Archived::Native(_) => KernelKind::SingBox,
            #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
            Archived::Managed(saved) => saved.binding().build.kind,
        }
    }
}

enum Purpose {
    Restart(KernelKind, Retry),
    Restore { crash_loop: bool },
    Repair,
}

impl RetryRequest {
    /// Never reuse the invalidated ticket. An exit can get two new chances
    /// if a reservation was cancelled or the network changed before admission.
    /// Neither a failed launch nor a user stop can enter this loop again.
    pub(crate) async fn reschedule<T, F>(mut attempt: impl FnMut() -> F) -> Result<T, Failure>
    where
        F: std::future::Future<Output = Result<T, Failure>>,
    {
        for _ in 0..2 {
            match attempt().await {
                Err(Failure::Busy) => {
                    // The worker has already released its writer and both
                    // lifecycle guards. Re-read the original exit after delay.
                    tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                }
                Err(Failure::Stale) => {}
                outcome => return outcome,
            }
        }
        attempt().await
    }

    /// A clean application exit persists a stop. An interrupted session must
    /// prove retirement and use the same durable limits as a live retry.
    /// Never treat a second call in this session as an application restart.
    pub fn startup(store: &Store, expected: Journal, key: &[u8; 32]) -> Result<Self, Failure> {
        let source = expected
            .active()
            .and_then(zephyr_kernel::recovery::Transition::current)
            .ok_or(Failure::Stale)?;
        let cold = ColdImage::open(store, key, source)?;
        let mut request = Self::startup_for(store, expected, cold.kind())?;
        if matches!(request.purpose, Purpose::Restart(..)) {
            request.cold = Some(Box::new(cold));
        }
        Ok(request)
    }

    fn startup_for(store: &Store, expected: Journal, kind: KernelKind) -> Result<Self, Failure> {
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
        Self::issue(store, expected, previous, owner, kind)
    }

    /// The previous application died during handoff. The target cannot
    /// prove readiness in this session, even if it reached Observing.
    pub(crate) fn interrupted(store: &Store, expected: Journal) -> Result<Self, Failure> {
        let change = expected.active().ok_or(Failure::Stale)?.change;
        let owner = ProcessOwner {
            operation: change.operation,
            ..ProcessOwner::primary(1)
        };
        let session = owner.run.durable().map_err(|_id| Failure::Frozen)?.session;
        if !matches!(
            expected.resume(),
            Resume::RollBack | Resume::VerifyTarget | Resume::VerifyRestore(_)
        ) || session == change.target.run.session
            || matches!(expected.resume(), Resume::VerifyRestore(run) if run.session == session)
            || store.read().map_err(|_io| Failure::Frozen)? != expected
        {
            return Err(Failure::Stale);
        }
        store.require_retired().map_err(|_io| Failure::Frozen)?;
        Ok(Self {
            expected,
            previous: change.target,
            owner,
            purpose: Purpose::Restore { crash_loop: false },
            cold: None,
        })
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
        Self::issue(store, expected, previous, owner, exit.kind)
    }

    fn issue(
        store: &Store,
        expected: Journal,
        previous: Snapshot,
        owner: ProcessOwner,
        kind: KernelKind,
    ) -> Result<Self, Failure> {
        store.require_retired().map_err(|_io| Failure::Frozen)?;
        if store.stop_requested().map_err(|_io| Failure::Frozen)? {
            return Err(Failure::Stopped);
        }
        let limit = store
            .retry(kind, RetryRole::Primary, previous.run)
            .map_err(|_error| Failure::Frozen)?;
        let purpose = match limit {
            Ok(ticket) => Purpose::Restart(kind, ticket),
            Err(_) if expected.active().is_some_and(|t| t.stage == Stage::Stable) => {
                Purpose::Restore { crash_loop: true }
            }
            Err(_) => Purpose::Repair,
        };
        Ok(Self {
            expected,
            previous,
            owner,
            purpose,
            cold: None,
        })
    }

    #[must_use]
    pub const fn due(&self) -> Option<Instant> {
        match &self.purpose {
            Purpose::Restart(_, ticket) => Some(ticket.due()),
            Purpose::Repair | Purpose::Restore { .. } => None,
        }
    }

    /// Never substitute the interrupted target for a missing fallback.
    pub(crate) fn image(&self) -> Option<Snapshot> {
        match self.purpose {
            Purpose::Restart(..) => Some(self.previous),
            Purpose::Restore { .. } => self.expected.active()?.fallback,
            Purpose::Repair => None,
        }
    }

    /// Preserve a single authenticated lookup opportunity across restarts.
    /// A restored run is already using its predecessor and cannot re-arm it.
    pub(crate) fn cold_fallback(&self) -> Option<RecoveryFallback> {
        let transition = self.expected.active()?;
        if transition.stage != Stage::Stable || !matches!(self.purpose, Purpose::Restart(..)) {
            return None;
        }
        transition.fallback.map(RecoveryFallback::Archived)
    }

    pub(crate) fn prepare_current(
        self,
        store: Store,
        root: &Path,
        key: &[u8; 32],
        sources: &RecoverySources,
        #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
        authorize: impl FnOnce(&Binding) -> std::io::Result<ManagedAccess>,
        active: &dyn Fn() -> bool,
    ) -> Result<Restart, Failure> {
        if sources.current.snapshot != self.previous {
            return Err(Failure::Stale);
        }
        let wanted = self.image().unwrap_or(self.previous);
        if let (Purpose::Restore { crash_loop: true }, Some(RecoveryFallback::Archived(old))) =
            (&self.purpose, &sources.fallback)
        {
            if self.image() != Some(*old) {
                return Err(Failure::Frozen);
            }
            return self.prepare_cold(
                store,
                root,
                key,
                #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
                authorize,
                active,
            );
        }
        let source = sources.get(wanted).map_err(|_missing| Failure::Frozen)?;
        if wanted != self.previous && !same_intent(&sources.current.access, &source.access) {
            return Err(Failure::Frozen);
        }
        match &source.access {
            // An ordinary fallback cannot authorize an extension restart.
            #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
            RecoveryAccess::Bundled(_) => Err(Failure::Frozen),
            RecoveryAccess::Native(expected) => {
                let plan = self.prepare(store, root, key, active)?;
                if plan
                    .material
                    .as_ref()
                    .is_some_and(|m| &m.binding != expected)
                {
                    return Err(Failure::Frozen);
                }
                Ok(Restart::Native(Box::new(plan)))
            }
            #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
            RecoveryAccess::Managed {
                binding,
                receipt,
                access,
            } => {
                let plan = self.prepare_managed(
                    store,
                    key,
                    |saved| {
                        if saved.binding() != binding.as_ref() {
                            return Err(std::io::ErrorKind::InvalidData.into());
                        }
                        (access.authorize)(saved.binding())?;
                        saved.replay_receipt(root, receipt, active)
                    },
                    active,
                )?;
                Ok(Restart::Managed(Box::new(plan), access.clone()))
            }
        }
        .and_then(|plan| plan.after_check(root, active))
    }

    pub fn prepare(
        self,
        store: Store,
        root: &Path,
        key: &[u8; 32],
        active: &dyn Fn() -> bool,
    ) -> Result<PreparedRetry, Failure> {
        self.prepare_with(store, active, |writer, id, snapshot| {
            let image = NativeImage::open(&writer, key, id).map_err(|_error| Failure::Frozen)?;
            drop(writer);
            native_material(image, root, snapshot, active)
        })
    }

    /// Release the installation journal before resolving or probing the
    /// saved build. A different profile cannot lend its authorization.
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    fn prepare_managed(
        self,
        store: Store,
        key: &[u8; 32],
        replay: impl FnOnce(Saved) -> std::io::Result<Delivery>,
        active: &dyn Fn() -> bool,
    ) -> Result<PreparedRetry<Binding, Delivery>, Failure> {
        let instance = self.owner.run.instance;
        self.prepare_with(store, active, |writer, id, snapshot| {
            let saved = Saved::open(&writer, key, id).map_err(|_io| Failure::Frozen)?;
            drop(writer);
            managed_material(saved, replay, snapshot, instance)
        })
    }

    fn require(&self, store: &Store, active: &dyn Fn() -> bool) -> Result<u64, Failure> {
        let revision = network::awake_revision().ok_or(Failure::Stale)?;
        if store.read().map_err(|_error| Failure::Frozen)? != self.expected
            || store.stop_requested().map_err(|_io| Failure::Frozen)?
            || !active()
        {
            return Err(Failure::Stale);
        }
        Ok(revision)
    }

    /// A resumed app has neither the previous foreground slot nor a trusted
    /// installation receipt. Decode the authenticated image once, then let
    /// the host establish fresh authority before any managed probe runs.
    pub(crate) fn prepare_cold(
        mut self,
        store: Store,
        root: &Path,
        key: &[u8; 32],
        #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
        authorize: impl FnOnce(&Binding) -> std::io::Result<ManagedAccess>,
        active: &dyn Fn() -> bool,
    ) -> Result<Restart, Failure> {
        let revision = self.require(&store, active)?;
        let Some(source) = self.image() else {
            return Ok(Restart::Native(Box::new(PreparedRetry {
                request: self,
                revision,
                material: None,
            })));
        };
        let archived = match self.cold.take() {
            Some(image) if image.snapshot == source => *image,
            Some(_) => return Err(Failure::Stale),
            None => ColdImage::open(&store, key, source)?,
        };
        let snapshot = archived.file;
        snapshot.confirm().map_err(|_io| Failure::Stale)?;
        // When the previous build already passed observation, its old
        // fallback must still serve the same profile, source and protection
        // choices. Interrupted handoffs deliberately restore a different intent.
        let previous = if matches!(self.purpose, Purpose::Restore { crash_loop: true }) {
            Some(ArchivedIntent::read(&store, key, self.previous)?)
        } else {
            None
        };
        drop(store);
        match archived.delivery {
            Archived::Native(native) => {
                if let Some(intent) = previous {
                    let binding: NativeBinding = serde_json::from_slice(native.context())
                        .map_err(|_json| Failure::Frozen)?;
                    if !matches!(&intent, ArchivedIntent::Native(prior) if native_matches(prior, &binding))
                    {
                        return Err(Failure::Frozen);
                    }
                }
                let material = native_material(native, root, snapshot, active)?;
                Ok(Restart::Native(Box::new(PreparedRetry {
                    request: self,
                    revision,
                    material: Some(Box::new(material)),
                })))
            }
            #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
            Archived::Managed(saved) => {
                if let Some(intent) = previous {
                    if !matches!(&intent, ArchivedIntent::Managed(prior) if managed_matches(prior, saved.binding()))
                    {
                        return Err(Failure::Frozen);
                    }
                }
                let access = authorize(saved.binding()).map_err(|_permission| Failure::Frozen)?;
                let material = managed_material(*saved, |image| {
                    let binding = image.binding().clone();
                    let build = (access.resolve)(&binding)?;
                    image.replay(build, &binding, active)
                }, snapshot, self.owner.run.instance)?;
                Ok(Restart::Managed(
                    Box::new(PreparedRetry {
                        request: self,
                        revision,
                        material: Some(Box::new(material)),
                    }),
                    access,
                ))
            }
        }.and_then(|plan| plan.after_check(root, active))
    }

    fn prepare_with<B, D>(
        self,
        store: Store,
        active: &dyn Fn() -> bool,
        read: impl FnOnce(Store, [u8; 16], AdmissionFiles) -> Result<Material<B, D>, Failure>,
    ) -> Result<PreparedRetry<B, D>, Failure> {
        let revision = self.require(&store, active)?;
        let material = if let Some(source) = self.image() {
            let snapshot = store
                .hold_snapshot(source.id)
                .map_err(|_io| Failure::Frozen)?;
            Some(Box::new(read(store, source.id, snapshot)?))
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

fn native_matches(current: &NativeBinding, old: &NativeBinding) -> bool {
    current.profile == old.profile && current.source_revision == old.source_revision
}

#[cfg(any(target_os = "linux", windows, target_os = "macos"))]
fn managed_matches(current: &Binding, old: &Binding) -> bool {
    current.profile == old.profile
        && current.elevated == old.elevated
        && current.source_revision == old.source_revision
        && current.build.kind == old.build.kind
        && current.scope == old.scope
        && current.committed_host() == old.committed_host()
        && current.selection_revision == old.selection_revision
}

fn same_intent(current: &RecoveryAccess, old: &RecoveryAccess) -> bool {
    match (current, old) {
        (RecoveryAccess::Native(a), RecoveryAccess::Native(b)) => native_matches(a, b),
        #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
        (
            RecoveryAccess::Managed { binding: a, .. },
            RecoveryAccess::Managed { binding: b, .. },
        ) => managed_matches(a, b),
        #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
        _ => false,
    }
}

enum ArchivedIntent {
    Native(NativeBinding),
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    Managed(Box<Binding>),
}

impl ArchivedIntent {
    fn read(store: &Store, key: &[u8; 32], source: Snapshot) -> Result<Self, Failure> {
        match ExtensionImage::open(store, key, source.id).map_err(|_image| Failure::Frozen)? {
            ExtensionImage::Native(image) => serde_json::from_slice(image.context())
                .map(Self::Native)
                .map_err(|_json| Failure::Frozen),
            #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
            ExtensionImage::Managed(image) => Saved::from_image(image)
                .map(|saved| Self::Managed(Box::new(saved.binding().clone())))
                .map_err(|_image| Failure::Frozen),
            #[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
            ExtensionImage::Managed(_) => Err(Failure::Frozen),
        }
    }
}

fn native_material(
    image: NativeImage,
    root: &Path,
    snapshot: AdmissionFiles,
    active: &dyn Fn() -> bool,
) -> Result<Material<NativeBinding, CheckedConfig>, Failure> {
    let binding: NativeBinding =
        serde_json::from_slice(image.context()).map_err(|_error| Failure::Frozen)?;
    let build = VerifiedBuild::open(root, KernelKind::SingBox).map_err(|_error| Failure::Frozen)?;
    let (source, mut checked) = image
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
    let launch = checked
        .verify_for_admission()
        .map_err(|_io| Failure::Frozen)?;
    Ok(Material {
        files: super::recovery::Admission {
            #[cfg(any(windows, target_os = "macos"))]
            host: None,
            snapshot,
            launch: Some(launch),
        },
        checked,
        binding,
        sockets,
    })
}

#[cfg(any(target_os = "linux", windows, target_os = "macos"))]
fn managed_material(
    saved: Saved,
    replay: impl FnOnce(Saved) -> std::io::Result<Delivery>,
    snapshot: AdmissionFiles,
    instance: u64,
) -> Result<Material<Binding, Delivery>, Failure> {
    if instance == 0 {
        return Err(Failure::Frozen);
    }
    let binding = saved.binding().clone();
    let mut checked = replay(saved).map_err(|_io| Failure::Frozen)?;
    let sockets = checked
        .sockets(binding.elevated)
        .map_err(|_io| Failure::Frozen)?;
    let launch = checked
        .verify_for_admission()
        .map_err(|_io| Failure::Frozen)?;
    #[cfg(any(windows, target_os = "macos"))]
    let host = if binding.elevated {
        let Delivery::Clash(clash) = &checked;
        Some(
            super::privileged::Hosted::prepare(&clash.checked, &clash.audited, instance)
                .map_err(|_host| Failure::Frozen)?,
        )
    } else {
        None
    };
    Ok(Material {
        files: super::recovery::Admission {
            #[cfg(any(windows, target_os = "macos"))]
            host,
            snapshot,
            launch: Some(launch),
        },
        checked,
        binding,
        sockets,
    })
}

struct Material<B, D> {
    // Hold the encrypted input, installation and exact checked directory
    // through the charge. A changed version requires fresh preparation.
    files: super::recovery::Admission,
    checked: D,
    binding: B,
    sockets: BTreeSet<(SocketAddr, NativeTransport)>,
}

/// Valid only for one stable image. The checked directory is independent
/// of the displaced process. No translation or probing during rollback.
pub(crate) struct Standby {
    snapshot: Snapshot,
    delivery: StandbyDelivery,
}

enum StandbyDelivery {
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    Bundled(
        Box<super::bundled::Standby>,
        std::sync::Arc<super::bundled::Access>,
    ),
    Native(Box<Material<NativeBinding, CheckedConfig>>),
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    Managed(Box<Material<Binding, Delivery>>, ManagedAccess),
}

pub(crate) struct FallbackCheck<'a> {
    pub root: &'a Path,
    pub key: &'a [u8; 32],
    pub source: Option<&'a RecoverySource>,
    pub authorize: &'a dyn Fn(&NativeBinding) -> std::io::Result<()>,
}

// Only preflight may project a pending profile reversal. Never put a
// projected policy into the standby or pass it to the process launcher.
#[cfg(any(target_os = "linux", windows, target_os = "macos"))]
type Projection<'a> = &'a dyn Fn(&Binding) -> std::io::Result<()>;

impl FallbackCheck<'_> {
    pub(crate) fn prepare(
        &self,
        store: &Store,
        old: Snapshot,
        instance: u64,
    ) -> std::io::Result<Standby> {
        self.prepare_with(
            store,
            old,
            instance,
            #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
            None,
        )
    }

    pub(crate) fn prepare_with(
        &self,
        store: &Store,
        old: Snapshot,
        instance: u64,
        #[cfg(any(target_os = "linux", windows, target_os = "macos"))] projection: Option<
            Projection<'_>,
        >,
    ) -> std::io::Result<Standby> {
        use std::io::ErrorKind;
        let policy = self
            .source
            .filter(|s| s.snapshot == old)
            .ok_or(ErrorKind::InvalidData)?;
        let file = store.hold_snapshot(old.id)?;
        let active = || matches!(store.stop_requested(), Ok(false));
        #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
        if projection.is_some() && !matches!(policy.access, RecoveryAccess::Managed { .. }) {
            return Err(ErrorKind::InvalidData.into());
        }
        let delivery = match &policy.access {
            #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
            RecoveryAccess::Bundled(access) => {
                let standby = access.bind(store, self.key, old)?;
                #[cfg(any(windows, target_os = "macos"))]
                let standby = {
                    let mut staged = standby;
                    staged.reserve_host(self.root, instance)?;
                    staged
                };
                StandbyDelivery::Bundled(Box::new(standby), std::sync::Arc::clone(access))
            }
            RecoveryAccess::Native(expected) => {
                (self.authorize)(expected)?;
                let image = NativeImage::open(store, self.key, old.id)?;
                let material = native_material(image, self.root, file, &active)
                    .map_err(|_check| ErrorKind::InvalidData)?;
                if &material.binding != expected {
                    return Err(ErrorKind::InvalidData.into());
                }
                StandbyDelivery::Native(Box::new(material))
            }
            #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
            RecoveryAccess::Managed {
                binding,
                access,
                receipt,
            } => {
                let saved = Saved::open(store, self.key, old.id)?;
                if saved.binding() != binding.as_ref() {
                    return Err(ErrorKind::InvalidData.into());
                }
                match projection {
                    Some(check) => check(binding)?,
                    None => (access.authorize)(binding)?,
                }
                let material = managed_material(
                    saved,
                    |image| image.replay_receipt(self.root, receipt, &active),
                    file,
                    instance,
                )
                .map_err(|_check| ErrorKind::InvalidData)?;
                StandbyDelivery::Managed(Box::new(material), access.clone())
            }
        };
        Ok(Standby {
            snapshot: old,
            delivery,
        })
    }
}

impl Standby {
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    pub(crate) fn needs_rollback_check(&self, expected: Option<Snapshot>) -> Result<bool, Failure> {
        if expected != Some(self.snapshot) {
            return Err(Failure::Stale);
        }
        match &self.delivery {
            StandbyDelivery::Managed(plan, _) => {
                #[cfg(any(windows, target_os = "macos"))]
                if plan.binding.elevated != plan.files.host.is_some() {
                    return Err(Failure::Frozen);
                }
                Ok(plan.binding.elevated)
            }
            StandbyDelivery::Bundled(plan, access) => {
                if plan.binding.snapshot != self.snapshot
                    || plan.binding.elevated != access.elevated
                {
                    return Err(Failure::Frozen);
                }
                Ok(true)
            }
            StandbyDelivery::Native(_) => Ok(false),
        }
    }

    #[cfg(any(windows, target_os = "macos"))]
    pub(crate) fn managed_prior(&self) -> Option<&Binding> {
        match &self.delivery {
            StandbyDelivery::Managed(plan, _) => Some(&plan.binding),
            _ => None,
        }
    }

    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    pub(crate) fn project_bundled(
        &mut self,
        undo: Option<&Binding>,
    ) -> std::io::Result<&mut super::bundled::Standby> {
        let StandbyDelivery::Bundled(plan, access) = &mut self.delivery else {
            return Err(std::io::ErrorKind::InvalidData.into());
        };
        match undo {
            Some(binding) => (access.project)(&plan.binding, binding)?,
            None => (access.authorize)(&plan.binding)?,
        }
        Ok(plan)
    }

    #[cfg(any(windows, target_os = "macos"))]
    pub(crate) fn prepare_rollback(
        &self,
        owner: ProcessOwner,
        projection: Option<Projection<'_>>,
    ) -> std::io::Result<()> {
        use std::io::ErrorKind;
        let StandbyDelivery::Managed(plan, access) = &self.delivery else {
            return Err(ErrorKind::InvalidData.into());
        };
        let host = plan.files.host.as_ref().ok_or(ErrorKind::InvalidData)?;
        match projection {
            Some(check) => check(&plan.binding)?,
            None => (access.authorize)(&plan.binding)?,
        }
        plan.files.confirm_files()?;
        plan.checked.verify_policy()?;
        let Delivery::Clash(clash) = &plan.checked;
        host.rollback_budget(&clash.checked, &clash.audited, owner.run.instance)
    }

    #[cfg(any(windows, target_os = "macos"))]
    pub(super) fn host(&self) -> Option<&super::privileged::Hosted> {
        match &self.delivery {
            StandbyDelivery::Managed(plan, _) => plan.files.host.as_ref(),
            StandbyDelivery::Bundled(plan, _) => plan.host.as_ref(),
            StandbyDelivery::Native(_) => None,
        }
    }

    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    pub(crate) fn release_bundled_file(&self) {
        if let StandbyDelivery::Bundled(plan, _) = &self.delivery {
            // A changed draft is not ours. It will block a future activation,
            // but cannot invalidate the already promoted extension.
            let _ = plan.run_file().retire();
        }
    }

    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    pub(crate) fn bundled(
        plan: Box<super::bundled::Standby>,
        access: std::sync::Arc<super::bundled::Access>,
    ) -> Self {
        Self {
            snapshot: plan.binding.snapshot,
            delivery: StandbyDelivery::Bundled(plan, access),
        }
    }

    pub(crate) fn confirm(&self, retiring: Option<super::OwnedPid>) -> std::io::Result<()> {
        self.confirm_with(
            retiring,
            #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
            None,
        )
    }

    pub(crate) fn confirm_with(
        &self,
        retiring: Option<super::OwnedPid>,
        #[cfg(any(target_os = "linux", windows, target_os = "macos"))] projection: Option<
            Projection<'_>,
        >,
    ) -> std::io::Result<()> {
        #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
        if projection.is_some() && !matches!(self.delivery, StandbyDelivery::Managed(..)) {
            return Err(std::io::ErrorKind::InvalidData.into());
        }
        let (files, sockets) = match &self.delivery {
            #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
            StandbyDelivery::Bundled(plan, access) => {
                (access.authorize)(&plan.binding)?;
                return plan.admit(retiring);
            }
            StandbyDelivery::Native(plan) => (&plan.files, &plan.sockets),
            #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
            StandbyDelivery::Managed(plan, access) => {
                match projection {
                    Some(check) => check(&plan.binding)?,
                    None => (access.authorize)(&plan.binding)?,
                }
                plan.checked.verify_policy()?;
                (&plan.files, &plan.sockets)
            }
        };
        // During A -> B -> C, A may require ports neither B nor C uses.
        // Only the process actually leaving the foreground may own a conflict.
        check_listeners(sockets, retiring)?;
        files.confirm()
    }

    pub(crate) fn restore<R: ForegroundRun>(
        prepared: Option<Self>,
        claim: ClaimedRollback<'_>,
        slot: SessionOwner<'_, R>,
        native: &dyn Fn(&NativeBinding) -> std::io::Result<()>,
        check: &dyn Fn(bool) -> std::io::Result<()>,
    ) -> Result<Option<Snapshot>, Failure> {
        if prepared.as_ref().map(|p| p.snapshot) != claim.fallback() {
            return Err(Failure::Frozen);
        }
        match prepared.map(|p| p.delivery) {
            #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
            Some(StandbyDelivery::Bundled(plan, access)) => {
                let allowed = |binding: &super::bundled::Binding| {
                    check(binding.elevated)?;
                    (access.authorize)(binding)
                };
                let mut host = slot.transfer::<super::bundled::Restored>(&allowed);
                let live = claim.execute_bundled(*plan, &mut host)?;
                let snapshot = live.snapshot;
                host.publish_with(live, ())
                    .map_err(|_commit| Failure::Frozen)?;
                Ok(Some(snapshot))
            }
            #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
            Some(StandbyDelivery::Managed(plan, access)) => {
                let allowed = |binding: &Binding| {
                    check(binding.elevated)?;
                    (access.authorize)(binding)
                };
                let mut host = slot.transfer::<ManagedRun>(&allowed);
                let live = AdmittedRetry(Action::Restore(Box::new(claim), Some(plan)))
                    .launch_managed(&mut host)?;
                host.publish_with(live, access.clone())
                    .map_err(|_commit| Failure::Frozen)?;
                Ok(None)
            }
            delivery => {
                #[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
                let _ = check;
                let material = match delivery {
                    Some(StandbyDelivery::Native(plan)) => Some(plan),
                    None => None,
                    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
                    Some(_) => return Err(Failure::Frozen),
                };
                let mut host = slot.transfer::<NativeRun>(native);
                let live =
                    AdmittedRetry(Action::Restore(Box::new(claim), material)).launch(&mut host)?;
                host.publish(live).map_err(|_commit| Failure::Frozen)?;
                Ok(None)
            }
        }
    }
}

pub struct PreparedRetry<B = NativeBinding, D = CheckedConfig> {
    request: RetryRequest,
    revision: u64,
    material: Option<Box<Material<B, D>>>,
}

impl<B, D> PreparedRetry<B, D> {
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    pub(crate) const fn restarts_current(&self) -> bool {
        self.request.due().is_some()
    }

    #[must_use]
    pub const fn previous(&self) -> Snapshot {
        self.request.previous
    }

    /// Revalidate under the short admission guard. Charge exactly one retry,
    /// or claim a single fallback if a stable run exhausted either budget.
    pub fn admit<'a, R>(
        self,
        store: &'a mut Store,
        supervisor: &'a Supervisor,
        host: &mut impl SessionHost<B, R>,
    ) -> Result<AdmittedRetry<'a, B, D>, Failure> {
        if self.request.image().is_some() != self.material.is_some() {
            return Err(Failure::Frozen);
        }
        let RetryRequest {
            expected,
            previous,
            owner,
            purpose,
            cold: _,
        } = self.request;
        let transition = expected.active().ok_or(Failure::Stale)?;
        if store.read().map_err(|_error| Failure::Frozen)? != expected
            || !network::awake_at(self.revision)
            || host.stopping()
        {
            return Err(Failure::Stale);
        }
        store.require_retired().map_err(|_io| Failure::Frozen)?;
        if store.stop_requested().map_err(|_io| Failure::Frozen)? {
            return Err(Failure::Stopped);
        }
        if let Some(material) = &self.material {
            material.files.confirm().map_err(|_io| Failure::Stale)?;
            host.authorize(&material.binding)
                .map_err(|_error| Failure::Frozen)?;
            check_listeners(&material.sockets, None).map_err(|_error| Failure::Frozen)?;
        }
        if !network::awake_at(self.revision) || host.stopping() {
            return Err(Failure::Stale);
        }
        let action = match purpose {
            Purpose::Restart(_, permit) => {
                let material = self.material.ok_or(Failure::Frozen)?;
                let run = owner.run.durable().map_err(|_id| Failure::Frozen)?;
                let claimed = store
                    .charge_restart(permit, run)
                    .map_err(|_error| Failure::Frozen)?;
                Action::Restart {
                    store,
                    supervisor,
                    expected: Box::new(claimed),
                    owner,
                    material,
                }
            }
            Purpose::Restore { crash_loop } => {
                let rollback = Rollback {
                    store,
                    supervisor,
                    expected: &expected,
                    owner,
                };
                Action::Restore(Box::new(rollback.claim(host, crash_loop)?), self.material)
            }
            Purpose::Repair => {
                store
                    .update(&expected, |j| j.restart_failed(previous))
                    .map_err(|_error| Failure::Frozen)?;
                Action::Repair(*transition)
            }
        };
        Ok(AdmittedRetry(action))
    }
}

enum Action<'a, B, D> {
    Restart {
        store: &'a mut Store,
        supervisor: &'a Supervisor,
        expected: Box<Journal>,
        owner: ProcessOwner,
        material: Box<Material<B, D>>,
    },
    Restore(Box<ClaimedRollback<'a>>, Option<Box<Material<B, D>>>),
    Repair(zephyr_kernel::recovery::Transition),
}

#[must_use]
pub struct AdmittedRetry<'a, B, D>(Action<'a, B, D>);

/// The journal already names this replacement, but until publication the
/// foreground cannot receive its exit. Reject it like a failed launch, not
/// another retryable death. The caller still owns the exclusive writer.
pub(crate) fn publish_replacement(
    store: &mut Store,
    snapshot: Snapshot,
    stopping: &dyn Fn() -> bool,
    publish: impl FnOnce() -> std::io::Result<()>,
) -> Result<(), Failure> {
    let stopped = stopping() || store.stop_requested().map_err(|_io| Failure::Frozen)?;
    if !stopped && publish().is_ok() {
        return Ok(());
    }
    let journal = store.read().map_err(|_io| Failure::Frozen)?;
    if journal
        .active()
        .and_then(zephyr_kernel::recovery::Transition::current)
        != Some(snapshot)
    {
        return Err(Failure::Frozen);
    }
    if stopped || stopping() || store.stop_requested().map_err(|_io| Failure::Frozen)? {
        store
            .update(&journal, Journal::stop)
            .map_err(|_io| Failure::Frozen)?;
        return Err(Failure::Stopped);
    }
    store.require_retired().map_err(|_io| Failure::Frozen)?;
    store
        .update(&journal, |j| j.restart_failed(snapshot))
        .map_err(|_io| Failure::Frozen)?;
    Err(Failure::RecoveryFailed)
}

impl AdmittedRetry<'_, NativeBinding, CheckedConfig> {
    pub fn launch(self, host: &mut impl SessionHost) -> Result<NativeRun, Failure> {
        self.launch_with(host, |supervisor, material, owner, snapshot, lifecycle| {
            let live = supervisor.start_native(
                material.checked,
                material.binding,
                owner,
                snapshot,
                lifecycle,
            )?;
            Ok((live.snapshot, live))
        })
    }
}

#[cfg(any(target_os = "linux", windows, target_os = "macos"))]
impl AdmittedRetry<'_, Binding, Delivery> {
    pub fn launch_managed(
        self,
        host: &mut impl SessionHost<Binding, ManagedRun>,
    ) -> Result<ManagedRun, Failure> {
        self.launch_with(host, |supervisor, material, owner, snapshot, lifecycle| {
            let live = supervisor.start_managed(
                material.checked,
                #[cfg(any(windows, target_os = "macos"))]
                material.files.host,
                material.binding,
                owner,
                snapshot,
                lifecycle,
            )?;
            Ok((live.snapshot, live))
        })
    }
}

impl<B, D> AdmittedRetry<'_, B, D> {
    fn launch_with<R, H: SessionHost<B, R>>(
        self,
        host: &mut H,
        start: impl FnOnce(
            &Supervisor,
            Material<B, D>,
            ProcessOwner,
            Snapshot,
            &mut H,
        ) -> std::io::Result<(Snapshot, R)>,
    ) -> Result<R, Failure> {
        let (store, supervisor, expected, owner, material) = match self.0 {
            Action::Restart {
                store,
                supervisor,
                expected,
                owner,
                material,
            } => (store, supervisor, expected, owner, material),
            Action::Restore(claimed, material) => {
                return claimed.execute_with(host, |_, supervisor, owner, snapshot, lifecycle| {
                    let ready = material.ok_or(std::io::ErrorKind::InvalidData)?;
                    // Admission already reserved a full handoff window. The
                    // service checks the original expiry again at StartCore.
                    ready.files.confirm_files()?;
                    check_listeners(&ready.sockets, None)?;
                    start(supervisor, *ready, owner, snapshot, lifecycle)
                });
            }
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
            let (proof, live) = start(supervisor, *material, owner, snapshot, host)?;
            if proof != snapshot {
                return Err(std::io::ErrorKind::InvalidData.into());
            }
            Ok(live)
        });
        if host.stopping() || store.stop_requested().map_err(|_io| Failure::Frozen)? {
            store
                .update(&expected, Journal::stop)
                .map_err(|_error| Failure::Frozen)?;
            return Err(Failure::Stopped);
        }
        store
            .update(&expected, |j| match &result {
                Ok(_) => j.restarted(previous, snapshot),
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
    fn rejected_publication_persists_failure_unless_stopped(
    ) -> Result<(), Box<dyn std::error::Error>> {
        for stop in [false, true] {
            let home = tempfile::tempdir()?;
            let mut store = Store::acquire(home.path())?;
            let target = Snapshot {
                id: [7; 16],
                run: ProcessOwner::primary(1).run.durable()?,
            };
            let change = Change {
                operation: 42,
                target,
            };
            let image = SealedSnapshot::seal(&[0; 32], target.id, vec![1])?;
            let pending = store.reserve(&Journal::default(), change, None, &[image])?;
            let applying = store.update(&pending, |j| j.apply(change, None))?;
            let watching = store.update(&applying, |j| j.verified(change))?;
            let now = Instant::now();
            let mut observation = Observation::new(change, now);
            observation.sample(change, now + Duration::from_secs(10), true)?;
            let stable = store.update(&watching, |j| j.promote(&observation))?;
            let replacement = Snapshot {
                run: ProcessOwner::primary(3).run.durable()?,
                ..target
            };
            let claimed =
                store.update(&stable, |j| j.claim_restart(target.run, replacement.run))?;
            let current = store.update(&claimed, |j| j.restarted(target, replacement))?;
            let reject = || Err(std::io::ErrorKind::Interrupted.into());
            assert_eq!(
                publish_replacement(&mut store, target, &|| false, reject),
                Err(Failure::Frozen)
            );
            assert_eq!(store.read()?, current);
            let result = publish_replacement(&mut store, replacement, &|| false, || {
                if stop {
                    Store::request_stop(home.path())?;
                }
                reject()
            });
            if stop {
                assert_eq!(result, Err(Failure::Stopped));
                assert_eq!(store.read()?.resume(), Resume::Stopped);
            } else {
                assert_eq!(result, Err(Failure::RecoveryFailed));
                assert_eq!(store.read()?.resume(), Resume::Repair);
            }
        }
        Ok(())
    }

    #[test]
    fn interrupted_first_start_claims_failure_without_opening_the_target(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use crate::core_manager::{core::session::NativeOwner, CoreData};
        let (supervisor, mut exits) = Supervisor::channel();
        let slot = std::sync::Mutex::new(CoreData::new());
        let mut host = NativeOwner::capture(&slot, 0, &|| false, &|_| panic!("no fallback"))?;
        for case in ["same-session", "stale-network", "stop", "interrupted"] {
            let home = tempfile::tempdir()?;
            let mut store = Store::acquire(home.path())?;
            let mut run = ProcessOwner::primary(4).run.durable()?;
            if case != "same-session" {
                run.session[0] ^= 1;
            }
            let target = Snapshot { id: [6; 16], run };
            let change = Change {
                operation: 42,
                target,
            };
            let failed = SealedSnapshot::seal(&[9; 32], target.id, vec![1])?;
            let pending = store.reserve(&Journal::default(), change, None, &[failed])?;
            let applying = store.update(&pending, |j| j.apply(change, None))?;
            let result = RetryRequest::interrupted(&store, applying.clone());
            if case == "same-session" {
                assert!(matches!(result, Err(Failure::Stale)));
                continue;
            }
            let request = result.unwrap();
            assert!(request.image().is_none());
            assert!(request.due().is_none());
            // The wrong key would fail immediately if the target were opened.
            let mut plan = request
                .prepare(store, home.path(), &[0; 32], &|| true)
                .unwrap();
            let mut writer = Store::acquire(home.path())?;
            if case == "stale-network" {
                plan.revision = plan.revision.wrapping_sub(1);
            } else if case == "stop" {
                Store::request_stop(home.path())?;
            }
            let admitted = plan.admit(&mut writer, &supervisor, &mut host);
            if case == "interrupted" {
                assert_eq!(
                    admitted.unwrap().launch(&mut host).err(),
                    Some(Failure::StartFailed)
                );
                assert_eq!(writer.read()?.active().unwrap().stage, Stage::StartFailed);
            } else {
                let expected = if case == "stop" {
                    Failure::Stopped
                } else {
                    Failure::Stale
                };
                assert_eq!(admitted.err(), Some(expected));
                assert_eq!(writer.read()?, applying);
            }
        }
        assert!(exits.try_recv().is_err());
        Ok(())
    }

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
        let old = Snapshot {
            id: [6; 16],
            run: zephyr_kernel::recovery::Run {
                instance: 97,
                ..run
            },
        };
        // A second grant is not required to prepare the current run.
        // The deliberately invalid older image must stay unopened.
        let backup = SealedSnapshot::seal(&[0; 32], old.id, vec![0])?;
        let pending = store.reserve(&Journal::default(), change, Some(old), &[backup, image])?;
        let applying = store.update(&pending, |j| j.apply(change, Some(old)))?;
        let watching = store.update(&applying, |j| j.verified(change))?;
        assert!(RetryRequest::startup_for(&store, watching.clone(), KernelKind::SingBox).is_err());
        let now = Instant::now();
        let mut observation = Observation::new(change, now);
        observation.sample(change, now + Duration::from_secs(10), true)?;
        let stable = store.update(&watching, |j| j.promote(&observation))?;
        let retry = RetryRequest::startup_for(&store, stable.clone(), KernelKind::SingBox).unwrap();
        assert!(
            matches!(retry.cold_fallback(), Some(RecoveryFallback::Archived(archived)) if archived == old)
        );
        assert!(retry.due().is_some());
        assert_eq!(retry.owner.operation, change.operation);
        assert_eq!(retry.previous, target);
        let verified = Snapshot {
            run: retry.owner.run.durable()?,
            ..target
        };
        let claimed = store.update(&stable, |j| j.claim_restart(target.run, verified.run))?;
        let current = store.update(&claimed, |j| j.restarted(target, verified))?;
        assert!(matches!(
            RetryRequest::startup_for(&store, stable, KernelKind::SingBox),
            Err(Failure::Stale)
        ));
        assert!(matches!(
            RetryRequest::startup_for(&store, current, KernelKind::SingBox),
            Err(Failure::Stale)
        ));
        Store::request_stop(home.path())?;
        assert!(matches!(
            retry.prepare(store, home.path(), &[0; 32], &|| true),
            Err(Failure::Stale)
        ));
        let (writer, stopped) = Store::startup(home.path())?.unwrap();
        assert!(matches!(
            RetryRequest::startup_for(&writer, stopped, KernelKind::SingBox),
            Err(Failure::Stale)
        ));
        Ok(())
    }

    #[test]
    fn archived_reference_is_not_a_live_grant() {
        use std::sync::Arc;
        let current = NativeBinding {
            profile: "selected".to_owned(),
            source_revision: [1; 32],
            intent_revision: 3,
        };
        let old = Snapshot {
            id: [2; 16],
            run: ProcessOwner::primary(1).run.durable().unwrap(),
        };
        let sources = RecoverySources {
            current: Arc::new(RecoverySource {
                snapshot: Snapshot {
                    id: [3; 16],
                    run: ProcessOwner::primary(3).run.durable().unwrap(),
                },
                access: RecoveryAccess::Native(current.clone()),
            }),
            fallback: Some(RecoveryFallback::Archived(old)),
        };
        assert!(sources.get(old).is_err());
        let mut previous = current.clone();
        previous.intent_revision = 1;
        assert!(native_matches(&current, &previous));
        previous.profile = "other".to_owned();
        assert!(!native_matches(&current, &previous));
        previous.profile.clone_from(&current.profile);
        previous.source_revision[0] ^= 1;
        assert!(!native_matches(&current, &previous));
    }

    #[tokio::test]
    async fn cancelled_reservation_reissues_only_the_original_exit(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use std::cell::Cell;
        let owner = ProcessOwner::primary(1);
        let exit = ExitReport {
            kind: KernelKind::SingBox,
            owner,
            code: None,
            class: ExitClass::Unknown,
            requested: false,
            process: None,
        };
        let target = Snapshot {
            id: [1; 16],
            run: owner.run.durable()?,
        };
        let a = Change {
            operation: owner.operation,
            target,
        };
        let b = Change {
            operation: 3,
            target: Snapshot {
                id: [2; 16],
                run: ProcessOwner::primary(3).run.durable()?,
            },
        };
        for action in ["cancel", "apply", "stop", "churn"] {
            let home = tempfile::tempdir()?;
            let mut store = Store::acquire(home.path())?;
            let seal = |id| SealedSnapshot::seal(&[1; 32], id, vec![1]);
            let reserved = store.reserve(&store.read()?, a, None, &[seal(target.id)?])?;
            let applying = store.update(&reserved, |j| j.apply(a, None))?;
            let observing = store.update(&applying, |j| j.verified(a))?;
            let now = Instant::now();
            let mut samples = Observation::new(a, now);
            samples.sample(a, now + Duration::from_secs(10), true)?;
            store.update(&observing, |j| j.promote(&samples))?;
            let mut routed = exit.clone();
            routed.kind = KernelKind::Xray;
            assert!(matches!(
                RetryRequest::schedule(&store, &routed).unwrap().purpose,
                Purpose::Restart(KernelKind::Xray, _)
            ));
            routed.requested = true;
            assert!(!routed.abrupt_primary());
            routed.requested = false;
            routed.kind = KernelKind::Mihomo;
            assert!(!routed.abrupt_primary());
            drop(store);
            let rounds = Cell::new(0);
            let result = RetryRequest::reschedule(|| async {
                rounds.set(rounds.get() + 1);
                let mut writer = Store::acquire(home.path()).unwrap();
                let retry = RetryRequest::schedule(&writer, &exit)?;
                if rounds.get() == 1 || action == "churn" {
                    let pending = writer
                        .reserve(
                            &writer.read().unwrap(),
                            b,
                            Some(target),
                            &[seal(b.target.id).unwrap()],
                        )
                        .unwrap();
                    if action == "apply" {
                        writer
                            .update(&pending, |j| j.apply(b, Some(target)))
                            .unwrap();
                    } else {
                        writer.update(&pending, |j| j.cancel(b)).unwrap();
                        writer.collect_snapshots().unwrap();
                        if action == "stop" {
                            Store::request_stop(home.path()).unwrap();
                        }
                    }
                }
                retry.require(&writer, &|| true)?;
                Ok(retry.previous)
            })
            .await;
            if action == "cancel" {
                assert_eq!(result, Ok(target));
                assert_eq!(rounds.get(), 2);
            } else if action == "stop" {
                assert_eq!(result, Err(Failure::Stopped));
                assert_eq!(rounds.get(), 2);
            } else {
                assert_eq!(result, Err(Failure::Stale));
                assert_eq!(rounds.get(), 3);
            }
        }
        Ok(())
    }
}
