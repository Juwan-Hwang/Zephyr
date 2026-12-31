//! Leave the bundled primary running throughout preparation. Only the host
//! holding its exact accepted generation may seal it as the stable fallback.
use super::{
    network,
    recovery::{ClaimedRollback, Failure, Rollback, SessionHost},
    ManagedChild, PrimaryPeer, ProcessOwner, Supervisor,
};
use crate::{
    core_manager::CoreData,
    kernel::{
        control::ready,
        providers::{recovery::Binding as ProfileBinding, Speed},
        state::{AcceptedText, AppliedConfig, EffectiveDns, ProfileSource, TunPatch},
    },
};
use sha2::{Digest as _, Sha256};
use std::{
    collections::BTreeMap,
    io,
    path::{Path, PathBuf},
    sync::Arc,
};
use tokio::time::{timeout_at, Instant};
use zephyr_kernel::{
    control::{Fact, Mode, ProxyEndpoint, RuntimeFacts},
    mihomo::Choices,
    recovery::Snapshot,
    ClashDialect, ClashRequest, Kernel,
};
use zephyr_kernel_install::{
    recovery::{
        BundledCheck, BundledDelivery, BundledImage, BundledLaunch, BundledSource, SealedSnapshot,
        Store,
    },
    AdmissionFiles,
};

#[cfg(any(windows, target_os = "macos", test))]
mod hosted;

fn stale() -> io::Error {
    io::ErrorKind::InvalidData.into()
}

fn require_vacant(paths: &zephyr_kernel::KernelPaths) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    let occupied = super::linux::occupied(&paths.exe, &paths.home, None)?;
    #[cfg(windows)]
    let occupied = crate::core_manager::core::core_process::win_stray::occupied(&paths.home);
    #[cfg(target_os = "macos")]
    let occupied = super::macos_root::occupied(&paths.exe)?;
    if occupied {
        return Err(stale());
    }
    Ok(())
}

#[cfg(all(test, target_os = "macos"))]
#[test]
fn bundled_recovery_without_controlling_terminal() -> io::Result<()> {
    use std::process::{Command, Stdio};
    const CHILD: &str = "ZEPHYR_TEST_DETACHED_RECOVERY";
    if std::env::var_os(CHILD).is_none() {
        let output = Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "kernel::supervisor::bundled::bundled_recovery_without_controlling_terminal",
            ])
            .env(CHILD, "1")
            .output()?;
        assert!(output.status.success(), "{output:?}");
        assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
        return Ok(());
    }

    // SAFETY: only this isolated test process changes its own session.
    if unsafe { libc::setsid() } == -1 {
        return Err(io::Error::last_os_error());
    }
    assert!(std::fs::File::open("/dev/tty").is_err());
    let temp = tempfile::tempdir()?;
    let home = temp.path().canonicalize()?;
    let paths = zephyr_kernel::KernelPaths {
        exe: home.join("test-primary"),
        canonical: home.join("profile.yaml"),
        rendered: home.join("run.yaml"),
        home,
    };
    std::fs::copy("/bin/cat", &paths.exe)?;
    require_vacant(&paths)?;
    // Hold the candidate open on stdin, then simulate its failed startup.
    let mut candidate = Command::new(&paths.exe).stdin(Stdio::piped()).spawn()?;
    let blocked = require_vacant(&paths);
    assert!(candidate.wait()?.success());
    assert!(blocked.is_err_and(|error| error.kind() == io::ErrorKind::InvalidData));
    require_vacant(&paths)
}

/// Copy only small fields under the core mutex. The weak peer is not a
/// signal capability. It expires on reload, replacement or user stop.
#[derive(Clone)]
pub struct Capture {
    peer: PrimaryPeer,
    network: u64,
    text: Arc<AcceptedText>,
    tun_patch: Option<TunPatch>,
    profile: Arc<ProfileSource>,
    args: Vec<String>,
    port: u16,
    secret: String,
    proxy: ProxyEndpoint,
    overlay: bool,
}

impl Capture {
    #[must_use]
    pub fn read(core: &CoreData) -> Option<Self> {
        let applied = core.applied()?;
        let profile = applied.text.profile.as_ref()?;
        if core.kernel() != Kernel::default().kind()
            || profile.name.is_empty()
            || profile.original.is_empty()
            || core.last_config_path() != Some(profile.name.as_str())
            || core.runtime_reload_unconfirmed()
            || core.run_ref() != Some(applied.run)
            || applied
                .tun_patch
                .is_some_and(|patch| patch.enabled != Some(false))
            || core.last_secret().is_empty()
            || (core.dns_overlay_applied() && applied.text.dns_input.is_none())
        {
            return None;
        }
        Some(Self {
            peer: core.process()?.primary_peer(applied.run),
            network: network::awake_revision()?,
            text: Arc::clone(&applied.text),
            tun_patch: applied.tun_patch,
            profile: Arc::clone(profile),
            args: core.last_custom_args()?.to_vec(),
            overlay: core.dns_overlay_applied(),
            port: core.last_port().filter(|p| *p != 0)?,
            secret: core.last_secret().to_owned(),
            proxy: core.last_proxy_endpoint().filter(|p| p.port != 0)?,
        })
    }

    #[must_use]
    pub fn profile(&self) -> &ProfileSource {
        &self.profile
    }

    /// Blocking build and process check on the worker, before any secret
    /// can be sent. The supplied paths must come from the desktop host.
    pub fn verify(
        self,
        home: &Path,
        exe: &Path,
        active: &dyn Fn() -> bool,
    ) -> io::Result<Verified> {
        let launch = BundledLaunch::verify(home, exe, &self.args, active)?;
        let verified = Verified {
            #[cfg(any(windows, target_os = "macos"))]
            hosted: hosted::Evidence::capture(&self, &launch)?,
            capture: Arc::new(self),
            launch: Arc::new(launch),
        };
        if !active() || !verified.matches() {
            return Err(stale());
        }
        Ok(verified)
    }
}

#[derive(Clone)]
pub struct Verified {
    capture: Arc<Capture>,
    launch: Arc<BundledLaunch>,
    #[cfg(any(windows, target_os = "macos"))]
    hosted: Option<Arc<hosted::Evidence>>,
}

impl Verified {
    pub(crate) const fn hosted(&self) -> bool {
        #[cfg(any(windows, target_os = "macos"))]
        return self.hosted.is_some();
        #[cfg(not(any(windows, target_os = "macos")))]
        false
    }

    #[cfg(any(windows, target_os = "macos"))]
    fn device(&self) -> Option<&zephyr_kernel::managed::TunPlan> {
        self.hosted.as_ref().map(|proof| &proof.plan)
    }

    #[cfg(not(any(windows, target_os = "macos")))]
    const fn device(&self) -> Option<&zephyr_kernel::managed::TunPlan> {
        None
    }

    fn matches(&self) -> bool {
        let saved = &self.capture;
        if !network::awake_at(saved.network)
            || self.launch.confirm().is_err()
            || !saved.peer.current()
        {
            return false;
        }
        #[cfg(any(windows, target_os = "macos"))]
        if let Some(proof) = &self.hosted {
            return proof.matches(&saved.peer);
        }
        saved
            .peer
            .owns_launch(self.launch.run(), saved.args.is_empty())
    }

    /// Enumerate only files reached by the accepted projection. The offline
    /// check independently re-reads and pins each exact digest.
    pub fn dependencies(
        &self,
        active: &dyn Fn() -> bool,
    ) -> io::Result<BTreeMap<String, [u8; 32]>> {
        self.launch
            .manifest(self.capture.text.delivered().as_bytes(), active)
    }

    async fn choices(&self, deadline: Instant) -> Option<Choices> {
        let saved = &self.capture;
        let current = || network::awake_at(saved.network);
        let read = |request: ClashRequest| async move {
            ready::read_primary(
                &saved.peer,
                saved.port,
                &saved.secret,
                &request,
                crate::core_manager::core::MAX_RESPONSE_SIZE,
                deadline,
                current,
            )
            .await
        };
        let (proxy_reply, provider_reply) = tokio::join!(
            read(ClashRequest::proxies()),
            read(ClashRequest::proxy_providers()),
        );
        let (proxies, providers) = (proxy_reply?, provider_reply?);
        let text = Arc::clone(&saved.text);
        let choices = tokio::task::spawn_blocking(move || {
            Choices::read(text.delivered(), &proxies, &providers)
        })
        .await
        .ok()??;
        (current() && saved.peer.current()).then_some(choices)
    }

    /// The host must recheck the observations, intent and ownership at admission.
    pub async fn observe(&self, mode: Mode, deadline: Instant) -> Option<Observation> {
        self.sample(deadline, true)
            .await
            .filter(|sample| sample.facts.mode == Fact::Kernel(mode))
    }

    async fn sample(&self, deadline: Instant, serving: bool) -> Option<Observation> {
        let capture = &self.capture;
        let peer = &capture.peer;
        if !network::awake_at(capture.network) {
            return None;
        }
        timeout_at(deadline, async {
            let request = ClashRequest::get_configs();
            // Both connections must independently prove their accepted peer
            // before replay can use either result.
            let (settings, rejected) = tokio::join!(
                ready::read_primary(
                    peer,
                    capture.port,
                    &capture.secret,
                    &request,
                    64 * 1024,
                    deadline,
                    || network::awake_at(capture.network),
                ),
                ready::reject_challenge(peer, capture.port, deadline),
            );
            rejected?;
            let configs: serde_json::Value = serde_json::from_slice(&settings?).ok()?;
            let mut facts = RuntimeFacts::UNKNOWN.read_configs(ClashDialect::Mihomo, &configs);
            if !matches!(facts.mode, Fact::Kernel(_))
                || facts.tun_enabled != Fact::Kernel(serving && self.device().is_some())
                || facts.endpoint != Fact::Kernel(serving.then_some(capture.proxy))
            {
                return None;
            }
            if serving {
                ready::bundled_handshake(
                    peer.connect(capture.proxy.port, deadline).await?,
                    capture.proxy.scheme,
                    false,
                )
                .await?;
                facts.endpoint = Fact::Observed(Some(capture.proxy));
            } else if !zephyr_kernel::mihomo::initial_routes_loaded(&configs)
                || ["port", "socks-port", "mixed-port"]
                    .iter()
                    .any(|name| configs.get(*name).and_then(serde_json::Value::as_u64) != Some(0))
            {
                return None;
            }
            let choices = self.choices(deadline).await?;
            #[cfg(any(windows, target_os = "macos"))]
            if let Some(proof) = &self.hosted {
                proof.sample(peer, serving).await?;
                if serving {
                    facts.tun_enabled = Fact::Observed(true);
                }
            }
            (peer.current() && network::awake_at(capture.network) && Instant::now() < deadline)
                .then_some(Observation {
                    verified: self.clone(),
                    facts,
                    choices: Arc::new(choices),
                })
        })
        .await
        .ok()
        .flatten()
    }

    /// No profile re-read or content hash while holding lifecycle locks.
    #[must_use]
    pub fn current(&self, core: &CoreData) -> bool {
        self.owns_slot(core) && self.matches()
    }

    /// A failed target may already have exited. Match the exact process
    /// handle and accepted delivery without requiring a live controller.
    pub(crate) fn owns_slot(&self, core: &CoreData) -> bool {
        let saved = &self.capture;
        core.instance_revision() == saved.peer.run.instance
            && !core.runtime_reload_unconfirmed()
            && core.extension_session().is_none()
            && core.run_ref() == Some(saved.peer.run)
            && core.applied().is_some_and(|a| {
                Arc::ptr_eq(&a.text, &saved.text) && a.tun_patch == saved.tun_patch
            })
            && core
                .process()
                .is_some_and(|p| saved.peer.process.ptr_eq(&Arc::downgrade(&p.0)))
            && core.last_port() == Some(saved.port)
            && core.dns_overlay_applied() == saved.overlay
            && core.last_secret() == saved.secret
            && core.last_config_path() == Some(saved.profile.name.as_str())
            && core.last_proxy_endpoint() == Some(saved.proxy)
            && core.last_custom_args() == Some(saved.args.as_slice())
    }
}

#[derive(Clone)]
pub struct Observation {
    verified: Verified,
    facts: RuntimeFacts,
    choices: Arc<Choices>,
}

impl Observation {
    pub(super) fn reset_network(&mut self, revision: u64) {
        Arc::make_mut(&mut self.verified.capture).network = revision;
    }

    /// Compare this complete authenticated readback with the accepted source
    /// projection. Call before acquiring any lifecycle guards.
    #[must_use]
    pub fn selections(&self, elevated: bool) -> Option<zephyr_kernel::managed::BundledSelections> {
        let Fact::Kernel(mode) = self.facts.mode else {
            return None;
        };
        let saved = &self.verified.capture;
        let bound = zephyr_kernel::managed::BundledSelections::bind(
            &saved.profile.name,
            saved.text.effective(),
            mode,
            Arc::clone(&self.choices),
        )?;
        if let Some(plan) = self.verified.device() {
            if !elevated || self.facts.tun_enabled != Fact::Observed(true) {
                return None;
            }
            bound.into_hosted_tun(
                zephyr_kernel::Platform::current(),
                plan,
                saved.text.speed.as_deref().map(Speed::proof).as_ref(),
            )
        } else if elevated {
            bound.into_private_tun(saved.text.speed.as_deref().map(Speed::proof).as_ref())
        } else {
            Some(bound)
        }
    }

    #[must_use]
    pub const fn verified(&self) -> &Verified {
        &self.verified
    }

    /// Re-sample under mode ownership before irreversible handoff. A
    /// successful authorization at an earlier preview is insufficient.
    pub async fn reconfirm(&self, deadline: Instant) -> bool {
        let Fact::Kernel(mode) = self.facts.mode else {
            return false;
        };
        self.verified
            .observe(mode, deadline)
            .await
            .is_some_and(|fresh| fresh.facts == self.facts && fresh.choices == self.choices)
    }

    /// Only the profile that produced the accepted generation can be sealed.
    /// Independently compare it with the current disk source before handoff.
    pub fn prepare(
        &self,
        root: &Path,
        host: [u8; 32],
        dependencies: &BTreeMap<String, [u8; 32]>,
        key: &[u8; 32],
        id: [u8; 16],
        active: &dyn Fn() -> bool,
    ) -> io::Result<(Fallback, SealedSnapshot)> {
        let saved = &self.verified.capture;
        if !active() || !self.verified.matches() {
            return Err(stale());
        }
        let snapshot = Snapshot {
            id,
            run: saved.peer.run.durable().map_err(|_id| stale())?,
        };
        let binding = self.binding(snapshot, host, dependencies.clone())?;
        if binding.elevated && self.facts.tun_enabled != Fact::Observed(true) {
            return Err(stale());
        }
        let fallback = self.check(
            root,
            binding,
            Arc::clone(&saved.text),
            self.verified.device(),
            active,
        )?;
        let sealed = fallback.seal(key, id)?;
        if !active() || !self.verified.matches() {
            return Err(stale());
        }
        Ok((fallback, sealed))
    }

    fn binding(
        &self,
        snapshot: Snapshot,
        host: [u8; 32],
        dependencies: BTreeMap<String, [u8; 32]>,
    ) -> io::Result<Binding> {
        let saved = &self.verified.capture;
        let Fact::Kernel(mode) = self.facts.mode else {
            return Err(stale());
        };
        Ok(Binding {
            snapshot,
            host,
            elevated: self.verified.device().is_some(),
            dependencies,
            mode,
            port: saved.port,
            secret: saved.secret.clone(),
            proxy: saved.proxy,
            overlay: saved.overlay,
            speed: saved.text.speed.as_deref().cloned(),
            topology: Some(topology(&self.choices)?),
            selections: self.choices.selections(),
            activation: None,
        })
    }

    fn check(
        &self,
        root: &Path,
        binding: Binding,
        text: Arc<AcceptedText>,
        device: Option<&zephyr_kernel::managed::TunPlan>,
        active: &dyn Fn() -> bool,
    ) -> io::Result<Fallback> {
        let launch = &self.verified.launch;
        let saved = &self.verified.capture;
        if binding.elevated != device.is_some() || !active() || !self.verified.matches() {
            return Err(stale());
        }
        let pool = effective_dns(&text, saved.overlay)?
            .checked_pool(root, &launch.paths().home)
            .map_err(io::Error::other)?;
        let bound = binding.encode()?;
        let source = BundledSource {
            profile: &saved.profile.name,
            context: &bound,
            original: saved.profile.original.as_bytes(),
            base: text.base(),
            effective: text.effective(),
            delivered: text.delivered().as_bytes(),
        };
        let speed = binding.speed.as_ref().map(Speed::proof);
        let check = if let Some(plan) = device {
            if !binding.dependencies.is_empty() || pool.is_some() {
                return Err(stale());
            }
            BundledCheck::prepare_hosted(
                root,
                Arc::clone(launch),
                &source,
                plan,
                speed.as_ref(),
                active,
            )?
        } else {
            BundledCheck::prepare(
                root,
                Arc::clone(launch),
                &source,
                &binding.dependencies,
                speed.as_ref(),
                active,
            )?
        };
        Ok(Fallback {
            pool,
            binding,
            check,
            text,
            network: saved.network,
        })
    }

    #[cfg(any(windows, target_os = "macos"))]
    pub(crate) fn prepare_device(
        &self,
        root: &Path,
        owner: ProcessOwner,
        device: crate::kernel::providers::recovery::DeviceEdit,
        host: [u8; 32],
        active: &dyn Fn() -> bool,
    ) -> io::Result<(ProfileBinding, Fallback)> {
        let saved = &self.verified.capture;
        let enable = !self.verified.hosted();
        if !active() || !self.verified.matches() || saved.overlay {
            return Err(stale());
        }
        let text = Arc::new(device_text(&saved.text, enable)?);
        let snapshot = Snapshot {
            id: uuid::Uuid::new_v4().into_bytes(),
            run: owner.run.durable().map_err(|_run| stale())?,
        };
        let edit = ProfileBinding {
            profile: saved.profile.name.clone(),
            build: Box::new(self.verified.launch.identity().clone()),
            elevated: enable,
            host_revision: Some(host),
            device: Some(device),
            scope: Sha256::digest(text.delivered().as_bytes()).into(),
            source_revision: Sha256::digest(saved.profile.original.as_bytes()).into(),
            intent_revision: owner.operation,
            preference: None,
            activation: None,
            selection_revision: None,
        };
        let mut binding = self.binding(snapshot, host, BTreeMap::new())?;
        binding.elevated = enable;
        binding.activation = Some(Box::new(edit.clone()));
        listeners(&text, &binding)?;
        let plan = if enable {
            let (plan, _) = zephyr_kernel::managed::TunPlan::from_bundled(
                text.delivered().as_bytes(),
                zephyr_kernel::Platform::current(),
                binding.speed.as_ref().map(Speed::proof).as_ref(),
            )
            .ok_or_else(stale)?;
            Some(plan)
        } else {
            None
        };
        let candidate = self.check(root, binding, text, plan.as_ref(), active)?;
        if candidate.pool.is_some() || !active() || !self.verified.matches() {
            return Err(stale());
        }
        Ok((edit, candidate))
    }
}

/// Prepare a new bundled primary from a profile while another kernel owns the
/// foreground slot. Candidate preparation seals the checked target once,
/// before lifecycle admission and while the old extension is still serving.
pub(crate) struct TargetInput {
    pub(crate) root: PathBuf,
    pub(crate) launch: Arc<BundledLaunch>,
    pub(crate) snapshot: Snapshot,
    pub(crate) host: [u8; 32],
    pub(crate) text: Arc<AcceptedText>,
    pub(crate) dependencies: BTreeMap<String, [u8; 32]>,
    pub(crate) secret: String,
    pub(crate) proxy: ProxyEndpoint,
    pub(crate) controller_port: u16,
    pub(crate) remembered: Option<(Option<String>, String)>,
    pub(crate) activation: ProfileBinding,
    pub(crate) speed: Option<Speed>,
}

pub(crate) fn prepare_target(
    target: TargetInput,
    active: &dyn Fn() -> bool,
) -> io::Result<Fallback> {
    let network = network::awake_revision().ok_or_else(stale)?;
    let TargetInput {
        root,
        launch,
        snapshot,
        host,
        text,
        dependencies,
        secret,
        proxy,
        controller_port: port,
        remembered,
        activation,
        speed,
    } = target;
    let profile = text.profile.as_ref().ok_or_else(stale)?;
    if snapshot.run.session == [0; 16]
        || snapshot.run.instance == 0
        || host == [0; 32]
        || profile.name.is_empty()
        || profile.original.is_empty()
        || port == 0
        || port == proxy.port
        || secret.is_empty()
        || activation.device.is_some()
        || (activation.activation.is_some() && activation.preference.is_some())
        || activation.host_revision != Some(host)
        || activation.profile != profile.name
        || activation.build.as_ref() != launch.identity()
        || activation.source_revision
            != <[u8; 32]>::from(Sha256::digest(profile.original.as_bytes()))
        || !active()
    {
        return Err(stale());
    }
    let mode = zephyr_kernel::mihomo::profile_mode(text.delivered()).ok_or_else(stale)?;
    let mut yaml: serde_yaml::Value =
        serde_yaml::from_str(text.delivered()).map_err(|_yaml| stale())?;
    yaml.apply_merge().map_err(|_merge| stale())?;
    let selections = zephyr_kernel::mihomo::profile_selectors(
        &yaml,
        speed.is_some(),
        remembered
            .as_ref()
            .map(|(group, node)| (group.as_deref(), node.as_str())),
    )
    .ok_or_else(stale)?;
    let dns = EffectiveDns::read(&yaml, false);
    let pool = dns
        .checked_pool(&root, &launch.paths().home)
        .map_err(|_error| stale())?;
    let binding = Binding {
        snapshot,
        host,
        elevated: false,
        dependencies: dependencies.clone(),
        port,
        secret,
        proxy,
        mode,
        overlay: false,
        speed,
        topology: None,
        selections,
        activation: Some(Box::new(activation)),
    };
    listeners(&text, &binding)?;
    let context = binding.encode()?;
    let source = BundledSource {
        profile: &profile.name,
        context: &context,
        original: profile.original.as_bytes(),
        base: text.base(),
        effective: text.effective(),
        delivered: text.delivered().as_bytes(),
    };
    let check = BundledCheck::prepare(
        &root,
        launch,
        &source,
        &dependencies,
        binding.speed.as_ref().map(Speed::proof).as_ref(),
        active,
    )?;
    let fallback = Fallback {
        pool,
        binding,
        check,
        text,
        network,
    };
    if !active() || !network::awake_at(network) {
        return Err(stale());
    }
    Ok(fallback)
}

fn topology(choices: &Choices) -> io::Result<[u8; 32]> {
    let bytes = serde_json::to_vec(&choices.topology()).map_err(|_json| stale())?;
    Ok(Sha256::digest(bytes).into())
}

/// Private intent from the sealed image. Never expose this object to the
/// webview or treat archived settings as fresh runtime observations.
#[derive(Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Binding {
    pub snapshot: Snapshot,
    pub host: [u8; 32],
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) elevated: bool,
    dependencies: BTreeMap<String, [u8; 32]>,
    pub(crate) port: u16,
    pub(crate) secret: String,
    proxy: ProxyEndpoint,
    pub(crate) mode: Mode,
    overlay: bool,
    pub(crate) speed: Option<Speed>,
    topology: Option<[u8; 32]>,
    selections: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    activation: Option<Box<ProfileBinding>>,
}

impl Binding {
    // A profile activation has no observed topology. A recovery snapshot
    // has no activation. Only a live device switch must have both.
    pub(crate) const fn device_switch(&self) -> bool {
        self.topology.is_some() && self.activation.is_some()
    }

    /// A completed observation can only finish publishing its target file.
    /// It cannot grant a fresh launch or reverse a committed device edit.
    pub(crate) fn publication(
        store: &Store,
        key: &[u8; 32],
        launch: Arc<BundledLaunch>,
        transition: &zephyr_kernel::recovery::Transition,
        profile: &str,
        active: &dyn Fn() -> bool,
    ) -> io::Result<(ProfileBinding, impl FnOnce() -> io::Result<()>)> {
        use zephyr_kernel_install::recovery::BundledRunFile;
        let target = transition.change.target;
        let session = ProcessOwner::primary(1)
            .run
            .durable()
            .map_err(|_run| stale())?
            .session;
        if transition.stage != zephyr_kernel::recovery::Stage::Publishing || !active() {
            return Err(stale());
        }
        // A retry within the publishing session also needs durable stop
        // evidence. The caller probes the primary lease and foreground slot.
        if target.run.session == session {
            let current = store.read()?;
            if current.resume() != zephyr_kernel::recovery::Resume::Stopped
                || current.active() != Some(transition)
            {
                return Err(stale());
            }
        }
        require_vacant(launch.paths())?;
        let files = store.hold_snapshot(target.id)?;
        let image = BundledImage::open(store, key, target.id)?;
        let context = image.context(&launch, profile)?;
        let (_, saved): (&str, Self) = serde_json::from_slice(context).map_err(|_json| stale())?;
        let (edit, old) = if saved.device_switch() {
            let edit = Self::interrupted_device(store, key, &launch, transition, profile)?;
            let id = transition.fallback.ok_or_else(stale)?.id;
            (
                edit,
                Some((
                    store.hold_snapshot(id)?,
                    BundledImage::open(store, key, id)?,
                )),
            )
        } else {
            (
                Self::interrupted_edit(&image, &launch, target, profile)?,
                None,
            )
        };
        let replay = image.replay(&launch, profile, context)?;
        let previous = old
            .as_ref()
            .map(|(_, prior)| prior.replay(&launch, profile, prior.context(&launch, profile)?))
            .transpose()?;
        let publish = BundledRunFile::resume_publication(
            Arc::clone(&launch),
            &replay,
            previous.as_ref(),
            active,
        )?;
        let prior_files = old.map(|(pin, _)| pin);
        Ok((edit, move || {
            files.confirm()?;
            if let Some(pin) = prior_files {
                pin.confirm()?;
            }
            require_vacant(launch.paths())?;
            publish()
        }))
    }

    /// A target is never a fallback grant. Only recover its conditional
    /// settings edit after matching the independently resolved launch.
    pub(crate) fn interrupted_edit(
        image: &BundledImage,
        launch: &BundledLaunch,
        snapshot: Snapshot,
        profile: &str,
    ) -> io::Result<ProfileBinding> {
        let context = image.context(launch, profile)?;
        let (_, saved): (&str, Self) = serde_json::from_slice(context).map_err(|_json| stale())?;
        let binding = Self::decode(context, snapshot, saved.host)?;
        let activation = binding.activation.ok_or_else(stale)?;
        let replay = image.replay(launch, profile, context)?;
        if binding.topology.is_some()
            || activation.device.is_some()
            || (activation.activation.is_some() && activation.preference.is_some())
            || activation.host_revision != Some(binding.host)
            || activation.profile != profile
            || activation.build.as_ref() != launch.identity()
            || activation.source_revision
                != <[u8; 32]>::from(Sha256::digest(replay.source().original))
        {
            return Err(stale());
        }
        Ok(*activation)
    }

    /// A sealed device edit is only evidence for reversing this exact pair.
    /// Never accept the target itself as a launchable recovery snapshot.
    pub(crate) fn interrupted_device(
        store: &Store,
        key: &[u8; 32],
        launch: &BundledLaunch,
        transition: &zephyr_kernel::recovery::Transition,
        profile: &str,
    ) -> io::Result<ProfileBinding> {
        let previous = transition.fallback.ok_or_else(stale)?;
        if transition.displaced != Some(previous) {
            return Err(stale());
        }
        let target = transition.change.target;
        let image = BundledImage::open(store, key, target.id)?;
        let context = image.context(launch, profile)?;
        let (_, saved): (&str, Self) = serde_json::from_slice(context).map_err(|_json| stale())?;
        let binding = Self::decode(context, target, saved.host)?;
        let edit = binding.activation.as_deref().ok_or_else(stale)?;
        let device = edit.device.ok_or_else(stale)?;
        let replay = image.replay(launch, profile, context)?;
        let old = BundledImage::open(store, key, previous.id)?;
        let old_context = old.context(launch, profile)?;
        let prior = Self::decode(old_context, previous, device.previous_host)?;
        let fallback = old.replay(launch, profile, old_context)?;
        let original = replay.source().original;
        if original != fallback.source().original
            || edit.profile != profile
            || edit.build.as_ref() != launch.identity()
            || edit.source_revision != <[u8; 32]>::from(Sha256::digest(original))
            || edit.intent_revision != transition.change.operation
        {
            return Err(stale());
        }
        binding.verify_switch(
            &prior,
            fallback.source().delivered,
            replay.source().delivered,
        )?;
        Ok(edit.clone())
    }

    fn verify_switch(&self, prior: &Self, old: &[u8], delivered: &[u8]) -> io::Result<()> {
        let edit = self.activation.as_deref().ok_or_else(stale)?;
        let device = edit.device.ok_or_else(stale)?;
        if !cfg!(any(windows, target_os = "macos"))
            || !self.device_switch()
            || prior.activation.is_some()
            || prior.host != device.previous_host
            || prior.elevated == self.elevated
            || prior.snapshot.run.session != self.snapshot.run.session
            || prior.snapshot.run.instance.checked_add(2) != Some(self.snapshot.run.instance)
            || !self.dependencies.is_empty()
            || edit.elevated != self.elevated
            || edit.activation.is_some()
            || edit.preference.is_some()
            || edit.selection_revision.is_some()
            || edit.host_revision != Some(self.host)
            || edit.scope != <[u8; 32]>::from(Sha256::digest(delivered))
        {
            return Err(stale());
        }
        // Keep all live choices, controller credentials, speed proof, mode
        // and listener intent. A device grant cannot also change these.
        let mut expected = prior.clone();
        expected.snapshot = self.snapshot;
        expected.host = self.host;
        expected.elevated = self.elevated;
        expected.activation.clone_from(&self.activation);
        let text = std::str::from_utf8(old).map_err(|_utf8| stale())?;
        if expected != *self || delivered != device_document(text, self.elevated)?.as_bytes() {
            return Err(stale());
        }
        Ok(())
    }

    fn decode(context: &[u8], snapshot: Snapshot, host: [u8; 32]) -> io::Result<Self> {
        let (version, binding): (&str, Self) =
            serde_json::from_slice(context).map_err(|_json| stale())?;
        if version != "zephyr/bundled-host/v2"
            || binding.snapshot != snapshot
            || binding.host != host
            || binding.device_switch()
                != binding
                    .activation
                    .as_deref()
                    .is_some_and(|edit| edit.device.is_some())
            || (binding.elevated
                && (!cfg!(any(windows, target_os = "macos"))
                    || !binding.dependencies.is_empty()
                    || binding.topology.is_none()))
            || binding.port == 0
            || binding.proxy.port == 0
            || binding.proxy.port == binding.port
            || binding.secret.is_empty()
            || binding.secret.chars().any(char::is_control)
            || binding.encode()? != context
        {
            return Err(stale());
        }
        Ok(binding)
    }

    fn encode(&self) -> io::Result<Vec<u8>> {
        serde_json::to_vec(&("zephyr/bundled-host/v2", self)).map_err(|_json| stale())
    }
}

#[cfg(any(windows, target_os = "macos", all(test, target_os = "linux")))]
fn device_text(saved: &AcceptedText, enable: bool) -> io::Result<AcceptedText> {
    let mut text = AcceptedText::new(device_document(saved.base(), enable)?);
    text.profile.clone_from(&saved.profile);
    text.speed.clone_from(&saved.speed);
    if let Some(input) = &saved.dns_input {
        text.dns_input = Some(device_document(input, enable)?);
    }
    if let Some(projection) = &saved.projection {
        text.projection = Some(device_document(projection, enable)?);
    }
    Ok(text)
}

/// Only an explicit full-device request may supply missing protection
/// defaults. Never silently replace a profile's own routing or DNS policy.
fn device_document(original: &str, enable: bool) -> io::Result<String> {
    use serde_yaml::Value;
    let mut document: Value = serde_yaml::from_str(original).map_err(|_yaml| stale())?;
    let mut resolved = document.clone();
    resolved.apply_merge().map_err(|_merge| stale())?;
    let mut tun = resolved
        .get("tun")
        .cloned()
        .unwrap_or_else(|| Value::Mapping(serde_yaml::Mapping::new()));
    let fields = tun.as_mapping_mut().ok_or_else(stale)?;
    let before = fields.get("enable").map_or(Some(false), Value::as_bool);
    if before != Some(!enable) {
        return Err(stale());
    }
    fields.insert(Value::from("enable"), Value::Bool(enable));
    if enable {
        fields
            .entry(Value::from("strict-route"))
            .or_insert(Value::Bool(true));
        fields.entry(Value::from("dns-hijack")).or_insert_with(|| {
            Value::Sequence(vec![Value::from("any:53"), Value::from("tcp://any:53")])
        });
    }
    document
        .as_mapping_mut()
        .ok_or_else(stale)?
        .insert(Value::from("tun"), tun);
    let result = serde_yaml::to_string(&document).map_err(|_yaml| stale())?;
    if serde_yaml::from_str::<Value>(&result).ok().as_ref() != Some(&document) {
        return Err(stale());
    }
    Ok(result)
}

/// The receipt is separate from the ciphertext consumed by reservation.
pub struct Fallback {
    pool: Option<zephyr_kernel_install::BundledPool>,
    binding: Binding,
    check: BundledCheck,
    text: Arc<AcceptedText>,
    network: u64,
}

impl Fallback {
    #[must_use]
    pub const fn snapshot(&self) -> Snapshot {
        self.binding.snapshot
    }

    pub(crate) fn binding(&self) -> Binding {
        self.binding.clone()
    }

    pub(crate) fn seal(&self, key: &[u8; 32], id: [u8; 16]) -> io::Result<SealedSnapshot> {
        if id != self.snapshot().id || !network::awake_at(self.network) {
            return Err(stale());
        }
        let profile = self.text.profile.as_ref().ok_or_else(stale)?;
        let context = self.binding.encode()?;
        let source = BundledSource {
            profile: &profile.name,
            context: &context,
            original: profile.original.as_bytes(),
            base: self.text.base(),
            effective: self.text.effective(),
            delivered: self.check.delivered(),
        };
        self.check.seal(&source, key, id)
    }

    /// Before stopping the old process, prove that the reserved image
    /// actually contains the delivery checked outside lifecycle locks.
    fn verify_reserved(&self, store: &Store, key: &[u8; 32]) -> io::Result<AdmissionFiles> {
        let profile = self.text.profile.as_ref().ok_or_else(stale)?;
        let files = store.hold_snapshot(self.snapshot().id)?;
        let image = BundledImage::open(store, key, self.snapshot().id)?;
        let replay = image.replay(self.check.launch(), &profile.name, &self.binding.encode()?)?;
        self.check.confirm_copies(replay.copies())?;
        let source = replay.source();
        if source.original != profile.original.as_bytes()
            || source.base != self.text.base()
            || source.effective != self.text.effective()
            || source.delivered != self.check.delivered()
        {
            return Err(stale());
        }
        self.check.confirm()?;
        files.confirm()?;
        Ok(files)
    }

    pub fn bind(
        self,
        store: &Store,
        key: &[u8; 32],
        active: &dyn Fn() -> bool,
    ) -> io::Result<Standby> {
        self.bind_with(store, key, active, None)
    }

    fn switch_delivery(&self, old: &Standby) -> io::Result<()> {
        let edit = self.binding.activation.as_ref().ok_or_else(stale)?;
        let profile = self.text.profile.as_ref().ok_or_else(stale)?;
        if self.network != old.network
            || self.text.profile != old.text.profile
            || self.pool.is_some()
            || old.pool.is_some()
            || edit.profile != profile.name
            || edit.build.as_ref() != self.check.launch().identity()
            || edit.source_revision != <[u8; 32]>::from(Sha256::digest(profile.original.as_bytes()))
        {
            return Err(stale());
        }
        self.binding.verify_switch(
            &old.binding,
            old.text.delivered().as_bytes(),
            self.check.delivered(),
        )?;
        old.confirm()
    }

    pub(super) fn bind_with(
        self,
        store: &Store,
        key: &[u8; 32],
        active: &dyn Fn() -> bool,
        previous: Option<&Standby>,
    ) -> io::Result<Standby> {
        let files = self.verify_reserved(store, key)?;
        let delivery = if let Some(old) = previous {
            self.switch_delivery(old)?;
            self.check.bind_switch(&old.delivery)?
        } else {
            if self.binding.device_switch() {
                return Err(stale());
            }
            self.check.bind(active)?
        };
        if self.binding.activation.is_some() {
            delivery.require_trial_slot()?;
        }
        let standby = Standby {
            #[cfg(any(windows, target_os = "macos"))]
            host: None,
            pool: self.pool,
            sockets: listeners(&self.text, &self.binding)?,
            dns: effective_dns(&self.text, self.binding.overlay)?,
            delivery,
            files,
            text: self.text,
            binding: self.binding,
            network: self.network,
        };
        standby.confirm()?;
        Ok(standby)
    }
}

fn effective_dns(text: &AcceptedText, overlay: bool) -> io::Result<EffectiveDns> {
    let yaml = serde_yaml::from_str(text.delivered()).map_err(|_parse| stale())?;
    Ok(EffectiveDns::read(&yaml, overlay))
}

/// Retain only revocable host authority after the first reservation. A
/// successor in the observation window must independently reopen the same
/// sealed image, never retain the original secret or live process.
pub struct Access {
    pub(crate) elevated: bool,
    pub first: std::sync::Mutex<Option<Fallback>>,
    pub authorize: Arc<Authorize>,
    pub(crate) project: Arc<Project>,
    pub reopen: Arc<Reopen>,
}

type Authorize = dyn Fn(&Binding) -> io::Result<()> + Send + Sync;
type Project = dyn Fn(&Binding, &ProfileBinding) -> io::Result<()> + Send + Sync;
type Reopen = dyn Fn(&Store, &[u8; 32], Snapshot) -> io::Result<Standby> + Send + Sync;

impl Access {
    pub(super) fn bind(
        &self,
        store: &Store,
        key: &[u8; 32],
        expected: Snapshot,
    ) -> io::Result<Standby> {
        let initial = self.first.lock().map_err(|_lock| stale())?.take();
        let standby = if let Some(first) = initial {
            if first.snapshot() != expected {
                return Err(stale());
            }
            first.bind(store, key, &|| matches!(store.stop_requested(), Ok(false)))?
        } else {
            (self.reopen)(store, key, expected)?
        };
        if standby.binding.snapshot != expected || standby.binding.elevated != self.elevated {
            return Err(stale());
        }
        (self.authorize)(&standby.binding)?;
        Ok(standby)
    }
}

type Sockets = std::collections::BTreeSet<(std::net::SocketAddr, zephyr_kernel::NativeTransport)>;

fn listeners(text: &AcceptedText, binding: &Binding) -> io::Result<Sockets> {
    let read = if binding.elevated {
        zephyr_kernel::mihomo::private_tun_listeners
    } else {
        zephyr_kernel::mihomo::rollback_listeners
    };
    let sockets = read(
        text.delivered(),
        binding.port,
        &binding.secret,
        binding.proxy,
    )
    .ok_or_else(stale)?;
    without_diagnostic(sockets, binding.speed.as_ref())
}

fn without_diagnostic(mut sockets: Sockets, receipt: Option<&Speed>) -> io::Result<Sockets> {
    // BundledCheck has verified the complete listener and its hidden group.
    // This pinned build cannot restore that listener with a port PATCH.
    if let Some(speed) = receipt {
        let diagnostic = (
            std::net::SocketAddr::from(([127, 0, 0, 1], speed.port)),
            zephyr_kernel::NativeTransport::Tcp,
        );
        if !sockets.remove(&diagnostic) {
            return Err(stale());
        }
    }
    Ok(sockets)
}

pub struct Standby {
    #[cfg(any(windows, target_os = "macos"))]
    pub(super) host: Option<super::privileged::Hosted>,
    pool: Option<zephyr_kernel_install::BundledPool>,
    sockets: Sockets,
    dns: EffectiveDns,
    delivery: BundledDelivery,
    files: AdmissionFiles,
    text: Arc<AcceptedText>,
    pub(crate) binding: Binding,
    network: u64,
}

/// Current desktop inputs for an interrupted handoff. None of these
/// authorities may be reconstructed from paths or settings in the image.
pub struct RecoveryIntent<'a> {
    pub root: &'a Path,
    pub launch: Arc<BundledLaunch>,
    pub profile: Arc<ProfileSource>,
    pub host: [u8; 32],
    pub snapshot: Snapshot,
}

impl RecoveryIntent<'_> {
    /// Run on a blocking worker with no lifecycle lock. Require both the
    /// journal's exact fallback and a fresh self-check of its actual bytes.
    pub fn reopen(
        self,
        store: &Store,
        key: &[u8; 32],
        active: &dyn Fn() -> bool,
    ) -> io::Result<Standby> {
        let network = network::awake_revision().ok_or_else(stale)?;
        if !active()
            || store.stop_requested()?
            || store
                .read()?
                .active()
                .and_then(|transition| transition.fallback)
                != Some(self.snapshot)
        {
            return Err(stale());
        }
        let files = store.hold_snapshot(self.snapshot.id)?;
        let image = BundledImage::open(store, key, self.snapshot.id)?;
        let context = image.context(&self.launch, &self.profile.name)?;
        let binding = Binding::decode(context, self.snapshot, self.host)?;
        if binding.topology.is_none() || binding.activation.is_some() {
            return Err(stale());
        }
        let replay = image.replay(&self.launch, &self.profile.name, context)?;
        if replay.source().original != self.profile.original.as_bytes() || !active() {
            return Err(stale());
        }
        let speed = binding.speed.as_ref().map(Speed::proof);
        let check = if binding.elevated {
            let (device, _) = zephyr_kernel::managed::TunPlan::from_bundled(
                replay.source().delivered,
                zephyr_kernel::Platform::current(),
                speed.as_ref(),
            )
            .ok_or_else(stale)?;
            BundledCheck::replay_hosted(
                self.root,
                self.launch,
                &replay,
                &device,
                speed.as_ref(),
                active,
            )?
        } else {
            BundledCheck::replay(
                self.root,
                self.launch,
                &replay,
                &binding.dependencies,
                speed.as_ref(),
                active,
            )?
        };
        let source = replay.source();
        let mut text = AcceptedText::new(source.base);
        text.speed = binding.speed.clone().map(Arc::new);
        text.profile = Some(self.profile);
        if binding.overlay || source.effective != source.base {
            text.dns_input = Some(source.effective.to_owned());
        }
        if source.delivered != source.effective.as_bytes() {
            text.projection = Some(
                std::str::from_utf8(source.delivered)
                    .map_err(|_utf8| stale())?
                    .to_owned(),
            );
        }
        let dns = effective_dns(&text, binding.overlay)?;
        let pool = dns
            .checked_pool(self.root, &check.launch().paths().home)
            .map_err(io::Error::other)?;
        let standby = Standby {
            #[cfg(any(windows, target_os = "macos"))]
            host: None,
            pool,
            sockets: listeners(&text, &binding)?,
            dns,
            delivery: check.bind(active)?,
            files,
            text: Arc::new(text),
            binding,
            network,
        };
        standby.confirm()?;
        if !active() || store.stop_requested()? {
            return Err(stale());
        }
        Ok(standby)
    }
}

pub struct Restored {
    pub(super) observation: Observation,
    pub child: ManagedChild,
    pub owner: ProcessOwner,
    pub started_at: std::time::Instant,
    pub snapshot: Snapshot,
    pub binding: Binding,
    pub(crate) applied: AppliedConfig,
    pub facts: RuntimeFacts,
    network: u64,
}

impl Restored {
    pub(crate) fn current(&self) -> bool {
        network::awake_at(self.network)
            && self.applied.run == self.owner.run
            && self.applied.text.profile.is_some()
            && self.child.primary_peer(self.owner.run).current()
    }
}

impl Standby {
    #[cfg(any(windows, target_os = "macos"))]
    pub(crate) fn reserve_host(&mut self, root: &Path, instance: u64) -> io::Result<()> {
        if self.host.is_some() {
            return Err(stale());
        }
        if self.binding.elevated {
            if self.pool.is_some()
                || (self.binding.activation.is_some() && !self.binding.device_switch())
            {
                return Err(stale());
            }
            self.confirm()?;
            self.host = Some(super::privileged::Hosted::rollback(
                &self.delivery,
                root,
                instance,
            )?);
            self.confirm()?;
        }
        Ok(())
    }

    /// Only the pinned, authenticated delivery may cross a network change.
    /// Do not carry forward a port reservation or a service budget as proof.
    pub(crate) fn revalidate_rollback(
        &mut self,
        #[cfg(any(windows, target_os = "macos"))] owner: ProcessOwner,
        retiring: Option<super::OwnedPid>,
        active: &dyn Fn() -> bool,
    ) -> io::Result<()> {
        let revision = network::awake_revision().ok_or_else(stale)?;
        if !self.check_rollback(
            #[cfg(any(windows, target_os = "macos"))]
            owner,
            retiring,
            active,
            revision,
        )? {
            return Err(stale());
        }
        self.network = revision;
        Ok(())
    }

    // Only a concurrent network notification can request another pass. A
    // failed file, socket or authenticated pipe check is always terminal.
    fn check_rollback(
        &self,
        #[cfg(any(windows, target_os = "macos"))] owner: ProcessOwner,
        retiring: Option<super::OwnedPid>,
        active: &dyn Fn() -> bool,
        revision: u64,
    ) -> io::Result<bool> {
        if !active() || listeners(&self.text, &self.binding)? != self.sockets {
            return Err(stale());
        }
        self.confirm_files()?;
        super::native::check_listeners(&self.sockets, retiring)?;
        #[cfg(any(windows, target_os = "macos"))]
        if let Some(host) = &self.host {
            if !self.binding.elevated || !active() {
                return Err(stale());
            }
            if !network::awake_at(revision) {
                return Ok(false);
            }
            host.bundled_budget(&self.delivery, owner.run.instance)?;
        } else if self.binding.elevated {
            return Err(stale());
        }
        #[cfg(not(any(windows, target_os = "macos")))]
        if self.binding.elevated {
            return Err(stale());
        }
        if !active() {
            return Err(stale());
        }
        Ok(network::awake_at(revision))
    }

    fn admit_rollback(
        &mut self,
        #[cfg(any(windows, target_os = "macos"))] owner: ProcessOwner,
        lifecycle: &dyn SessionHost<Binding, Restored>,
        active: &dyn Fn() -> bool,
    ) -> io::Result<()> {
        // A failed device check replays address adds; retiring that child can
        // also deliver late deletes. Never repeat installation or spawn.
        for _ in 0..3 {
            let revision = network::awake_revision().ok_or_else(stale)?;
            if !self.check_rollback(
                #[cfg(any(windows, target_os = "macos"))]
                owner,
                None,
                active,
                revision,
            )? {
                continue;
            }
            lifecycle.authorize(&self.binding)?;
            if !active() {
                return Err(io::ErrorKind::Interrupted.into());
            }
            if network::awake_at(revision) {
                self.network = revision;
                return Ok(());
            }
        }
        Err(stale())
    }

    #[cfg(all(test, target_os = "linux"))]
    pub(crate) fn stage_interrupted_trial(&mut self) -> io::Result<()> {
        self.delivery.after_retirement()?;
        self.delivery.install_trial(&|| true)?;
        let startup = self.delivery.controller_only(&|| true)?;
        startup.confirm()?;
        self.delivery.run_file().confirm_trial()
    }

    pub(super) const fn run_file(&self) -> &zephyr_kernel_install::recovery::BundledRunFile {
        self.delivery.run_file()
    }

    pub(crate) fn admit(&self, retiring: Option<super::OwnedPid>) -> io::Result<()> {
        // A validated device image alone is not an authorization to start it.
        #[cfg(any(windows, target_os = "macos"))]
        if let Some(host) = &self.host {
            if !self.binding.elevated {
                return Err(stale());
            }
            host.confirm(None)?;
        } else if self.binding.elevated {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        #[cfg(not(any(windows, target_os = "macos")))]
        if self.binding.elevated {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        super::native::check_listeners(&self.sockets, retiring)?;
        self.confirm()
    }

    pub fn confirm(&self) -> io::Result<()> {
        if !network::awake_at(self.network) {
            return Err(stale());
        }
        self.confirm_files()
    }

    fn confirm_files(&self) -> io::Result<()> {
        if let Some(pool) = &self.pool {
            pool.check()?;
        }
        self.files.confirm()?;
        self.delivery.confirm()
    }

    /// Only a new process held exclusively by this rollback can receive
    /// writes. A 204 response may still leave an unhealthy pin unchanged.
    async fn replay(
        &self,
        verified: &Verified,
        active: &(dyn Fn() -> bool + Sync),
        deadline: Instant,
    ) -> io::Result<Observation> {
        let capture = &verified.capture;
        let current = || active() && network::awake_at(self.network);
        let mut retry_ms = 2;
        let sample = loop {
            if !current() || !capture.peer.current() || Instant::now() >= deadline {
                return Err(stale());
            }
            if let Some(sample) = verified.sample(deadline, false).await {
                break sample;
            }
            let next = Instant::now() + std::time::Duration::from_millis(retry_ms);
            tokio::time::sleep_until(next.min(deadline)).await;
            retry_ms = (retry_ms * 2).min(30);
        };
        let expected = &self.binding;
        if sample.facts.mode != Fact::Kernel(self.delivery.initial_mode()) {
            return Err(stale());
        }
        let observed_topology = topology(&sample.choices)?;
        let (target_topology, target_selections) = if let Some(saved) = expected.topology {
            (saved, expected.selections.clone())
        } else {
            let mut selections = sample.choices.selections();
            selections.extend(expected.selections.clone());
            (observed_topology, selections)
        };
        if observed_topology != target_topology {
            return Err(stale());
        }
        let global_verified = |choices: &Choices| {
            expected.topology.is_some()
                || expected.mode != Mode::Global
                || expected.selections.get("GLOBAL").is_some_and(|target| {
                    if target == "DIRECT" {
                        choices.selected("GLOBAL") == Some("DIRECT")
                    } else {
                        choices.selector_route("GLOBAL", Some(target))
                            == Some(zephyr_kernel::control::GlobalRoute::Confirmed)
                    }
                })
        };
        let mut writes = sample
            .choices
            .restore(&target_selections)
            .ok_or_else(stale)?;
        if sample.facts.mode != Fact::Kernel(expected.mode) {
            writes.push(ClashRequest::patch_mode(expected.mode.as_str()));
        }
        for request in writes {
            if !current() {
                return Err(stale());
            }
            ready::write_primary(
                &capture.peer,
                capture.port,
                &capture.secret,
                &request,
                deadline,
                current,
            )
            .await
            .ok_or_else(stale)?;
        }
        // Even an initial Direct mode is confined to the controller-only
        // process. Do not expose a single inbound until an independent
        // observation proves the entire original path and intended mode.
        let closed = verified.sample(deadline, false).await.ok_or_else(stale)?;
        if !current()
            || closed.facts.mode != Fact::Kernel(expected.mode)
            || topology(&closed.choices)? != target_topology
            || closed.choices.selections() != target_selections
            || !global_verified(&closed.choices)
        {
            return Err(stale());
        }
        self.confirm()?;
        #[cfg(any(windows, target_os = "macos"))]
        let opening = if let Some(plan) = verified.device().cloned() {
            Some(
                tokio::task::spawn_blocking(move || super::tun::changes::opening(&plan))
                    .await
                    .map_err(|_| stale())??,
            )
        } else {
            None
        };
        ready::write_primary(
            &capture.peer,
            capture.port,
            &capture.secret,
            &self.delivery.open_ports(),
            deadline,
            current,
        )
        .await
        .ok_or_else(stale)?;
        let confirmed = loop {
            if let Some(observed) = verified.observe(expected.mode, deadline).await {
                break observed;
            }
            // The PATCH is never repeated. The device and both route tables
            // can take longer to converge than the authenticated readback.
            if !expected.elevated
                || !current()
                || !capture.peer.current()
                || Instant::now() >= deadline
            {
                return Err(stale());
            }
            tokio::time::sleep_until(
                deadline.min(Instant::now() + std::time::Duration::from_millis(50)),
            )
            .await;
        };
        if !current()
            || topology(&confirmed.choices)? != target_topology
            || confirmed.choices.selections() != target_selections
            || !global_verified(&confirmed.choices)
        {
            return Err(stale());
        }
        #[cfg(any(windows, target_os = "macos"))]
        if let Some(pending) = opening {
            pending.opened(&ManagedChild(
                capture.peer.process.upgrade().ok_or_else(stale)?,
            ))?;
        }
        Ok(confirmed)
    }

    fn launch(
        mut self,
        supervisor: &Supervisor,
        owner: ProcessOwner,
        snapshot: Snapshot,
        store: &Store,
        active: &dyn Fn() -> bool,
        rollback: Option<&dyn SessionHost<Binding, Restored>>,
    ) -> io::Result<Restored> {
        // Called only after execute_with retires the failed primary and
        // the host reauthorizes the original binding. Keep admission strict.
        store.require_retired()?;
        if !active() {
            return Err(stale());
        }
        self.delivery.after_retirement()?;
        if let Some(lifecycle) = rollback {
            self.admit_rollback(
                #[cfg(any(windows, target_os = "macos"))]
                owner,
                lifecycle,
                active,
            )?;
        } else {
            self.admit(None)?;
        }
        let local_lease = (!self.binding.elevated)
            .then(|| store.bundled_input())
            .transpose()?;
        // The lease excludes supervised launches, not an orphan started
        // outside the journal. Check before publication and again on launch.
        require_vacant(self.delivery.paths())?;
        if self.binding.activation.is_some() {
            self.delivery.install_trial(active)?;
        } else {
            self.delivery.install(active)?;
        }
        let launch = self.delivery.installed()?;
        require_vacant(launch.paths())?;
        if !active() || !network::awake_at(self.network) {
            return Err(stale());
        }
        let (child, closed) = if let Some(lease) = local_lease {
            let closed = self.delivery.controller_only(active)?;
            let filename = closed.command().args.last().ok_or_else(stale)?.clone();
            let mut command = crate::kernel::launch::command(closed.command());
            #[cfg(target_os = "linux")]
            super::linux::unprivileged(&mut command);
            closed.attach(&mut command, lease)?;
            closed.confirm()?;
            let reservation = super::UnsentPool(
                self.pool
                    .as_ref()
                    .map(zephyr_kernel_install::BundledPool::reserve)
                    .transpose()?,
            );
            if !active() || !network::awake_at(self.network) {
                return Err(stale());
            }
            let child = Supervisor::launch(command, None, reservation)?;
            super::lock(&child.0).recovery_file = Some(filename);
            (child, Some(closed))
        } else {
            #[cfg(not(any(windows, target_os = "macos")))]
            return Err(stale());
            #[cfg(any(windows, target_os = "macos"))]
            {
                let host = self.host.take().ok_or_else(stale)?;
                (
                    host.start_rollback(&self.delivery, owner.run.instance)?,
                    None,
                )
            }
        };
        let started_at = std::time::Instant::now();
        supervisor.track(&child);
        #[cfg(windows)]
        let output = self
            .binding
            .elevated
            .then(|| super::output::Capture::service(None));
        #[cfg(not(windows))]
        let output = None;
        supervisor.register(&child, owner, Kernel::default(), output);
        let runtime = tokio::runtime::Handle::current();
        let capture = Capture {
            peer: child.primary_peer(owner.run),
            network: self.network,
            text: Arc::clone(&self.text),
            tun_patch: None,
            profile: self.text.profile.clone().ok_or_else(stale)?,
            args: Vec::new(),
            port: self.binding.port,
            secret: self.binding.secret.clone(),
            proxy: self.binding.proxy,
            overlay: self.binding.overlay,
        };
        let verified = Verified {
            #[cfg(any(windows, target_os = "macos"))]
            hosted: hosted::Evidence::capture(&capture, launch)?,
            capture: Arc::new(capture),
            launch: Arc::clone(launch),
        };
        if verified.device().is_some() != self.binding.elevated || !verified.matches() {
            return Err(stale());
        }
        let deadline = Instant::now() + std::time::Duration::from_secs(10);
        let permitted = || {
            closed.as_ref().is_none_or(|file| file.confirm().is_ok())
                && matches!(store.stop_requested(), Ok(false))
        };
        let observation = runtime.block_on(self.replay(&verified, &permitted, deadline))?;
        self.confirm()?;
        let owner_pid = child.identity().ok_or_else(stale)?;
        // Hosted samples already used the transferred process handle for all
        // listeners. Do not try to reopen a privileged process by PID.
        if (!self.binding.elevated && !super::owns_listeners(owner_pid, &self.sockets))
            || !verified.matches()
            || !active()
        {
            return Err(stale());
        }
        runtime.spawn(super::monitor(Arc::downgrade(&child.0)));
        Ok(Restored {
            child,
            owner,
            started_at,
            snapshot,
            binding: self.binding,
            applied: AppliedConfig {
                run: owner.run,
                text: self.text,
                report: self.delivery.report().clone(),
                tun_patch: None,
                dns: self.dns,
            },
            network: self.network,
            facts: observation.facts,
            observation,
        })
    }
}

impl Rollback<'_, '_> {
    pub fn bundled(
        self,
        standby: Standby,
        host: &mut impl SessionHost<Binding, Restored>,
        crash_loop: bool,
    ) -> Result<Restored, Failure> {
        if self.expected.active().and_then(|t| t.fallback) != Some(standby.binding.snapshot) {
            return Err(Failure::Stale);
        }
        standby.confirm().map_err(|_stale| Failure::Stale)?;
        host.authorize(&standby.binding)
            .map_err(|_denied| Failure::Stale)?;
        self.claim(host, crash_loop)?.execute_bundled(standby, host)
    }
}

impl ClaimedRollback<'_> {
    pub(crate) fn execute_bundled(
        self,
        standby: Standby,
        host: &mut impl SessionHost<Binding, Restored>,
    ) -> Result<Restored, Failure> {
        if self.fallback() != Some(standby.binding.snapshot) {
            return Err(Failure::Stale);
        }
        self.execute_with(host, |store, supervisor, owner, snapshot, lifecycle| {
            lifecycle.authorize(&standby.binding)?;
            let active = || !lifecycle.stopping() && matches!(store.stop_requested(), Ok(false));
            let live =
                standby.launch(supervisor, owner, snapshot, store, &active, Some(lifecycle))?;
            lifecycle.authorize(&live.binding)?;
            lifecycle.commit(&live)?;
            if !live.current() || live.child.try_wait()?.is_some() {
                return Err(stale());
            }
            Ok((live.snapshot, live))
        })
    }
}

pub(crate) struct StartInput<'a> {
    pub(crate) standby: Standby,
    pub(crate) binding: &'a Binding,
    pub(crate) owner: ProcessOwner,
    pub(crate) snapshot: Snapshot,
    pub(crate) store: &'a Store,
}

impl super::Supervisor {
    pub(crate) fn start_bundled(
        &self,
        input: StartInput<'_>,
        host: &mut impl SessionHost<Binding, Restored>,
    ) -> io::Result<Restored> {
        let StartInput {
            standby,
            binding,
            owner,
            snapshot,
            store,
        } = input;
        if standby.binding.snapshot != snapshot || standby.binding != *binding {
            return Err(stale());
        }
        host.authorize(binding)?;
        if host.stopping() || store.stop_requested()? {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let active = || !host.stopping() && matches!(store.stop_requested(), Ok(false));
        let live = standby.launch(self, owner, snapshot, store, &active, None)?;
        host.authorize(&live.binding)?;
        host.commit(&live)?;
        if !live.current() || live.child.try_wait()?.is_some() {
            return Err(stale());
        }
        Ok(live)
    }
}

#[cfg(all(test, target_os = "linux"))]
pub(crate) mod tests {
    use super::*;
    use std::{fs, net::TcpListener, path::PathBuf, process::Stdio, time::Duration};
    use zephyr_kernel::Platform;

    #[test]
    fn device_edit_keeps_each_accepted_layer_and_drops_the_wake_override() -> io::Result<()> {
        let mut original = AcceptedText::new("mode: rule\n");
        original.profile = Some(Arc::new(ProfileSource {
            name: "test.yaml".into(),
            original: "mode: rule\n".into(),
        }));
        original.wake_tun = Some(false);
        original.dns_input = Some("mode: global\n".into());
        original.projection = Some("mode: direct\n".into());
        let next = device_text(&original, true)?;
        assert!(next.profile == original.profile);
        assert_eq!(next.wake_tun, None);
        assert_eq!(next.base(), device_document(original.base(), true)?);
        assert_eq!(
            next.effective(),
            device_document(original.effective(), true)?
        );
        assert_eq!(
            next.delivered(),
            device_document(original.delivered(), true)?
        );
        original.dns_input = Some(next.effective().into());
        assert!(device_text(&original, true).is_err());
        Ok(())
    }

    #[test]
    fn device_projection_preserves_policy_and_refuses_weaker_explicit_settings() -> io::Result<()> {
        let original = "external-controller: 127.0.0.1:9090\nsecret: abcdefghijklmnopqrstuvwxyz012345\nmixed-port: 7890\nrules: ['MATCH,REJECT']\n";
        let enabled = device_document(original, true)?;
        let valid = |yaml: &str| {
            zephyr_kernel::managed::TunPlan::from_bundled(yaml.as_bytes(), Platform::Windows, None)
                .is_some()
        };
        assert!(valid(&enabled));
        assert!(device_document(&enabled, true).is_err());
        assert!(device_document(original, false).is_err());
        let off = device_document(&enabled, false)?;
        assert!(!valid(&off));
        assert_eq!(device_document(&off, true)?, enabled);
        for explicit in ["strict-route: false", "dns-hijack: ['any:53']"] {
            let source = format!("{original}tun: {{enable: false, {explicit}}}\n");
            assert!(!valid(&device_document(&source, true)?));
        }
        let mut parsed: serde_yaml::Value = serde_yaml::from_str(&enabled).unwrap();
        parsed.as_mapping_mut().unwrap().remove("tun");
        assert_eq!(
            parsed,
            serde_yaml::from_str::<serde_yaml::Value>(original).unwrap()
        );
        Ok(())
    }

    pub(in crate::kernel::supervisor) async fn select(
        verified: &Verified,
        member: &str,
        until: Instant,
    ) -> io::Result<()> {
        write(verified, &ClashRequest::select("Route", member), until).await
    }

    pub(in crate::kernel) async fn write(
        verified: &Verified,
        request: &ClashRequest,
        until: Instant,
    ) -> io::Result<()> {
        let capture = &verified.capture;
        ready::write_primary(
            &capture.peer,
            capture.port,
            &capture.secret,
            request,
            until,
            || capture.network == super::super::network::revision(),
        )
        .await
        .ok_or_else(stale)
    }

    pub(in crate::kernel::supervisor) async fn exercise_local_rule(
        proxy: ProxyEndpoint,
    ) -> io::Result<()> {
        use tokio::{
            io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader},
            net::TcpStream,
        };
        let receiver = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let port = receiver.local_addr()?.port();
        let request = |host: &'static str| async move {
            let mut stream = TcpStream::connect(("127.0.0.1", proxy.port)).await?;
            let message = format!("GET http://{host}:{port}/test HTTP/1.1\r\nHost: {host}:{port}\r\nConnection: close\r\n\r\n");
            stream.write_all(message.as_bytes()).await?;
            let mut status = String::new();
            BufReader::new(stream).read_line(&mut status).await?;
            Ok::<_, io::Error>(status)
        };
        let allowed = async {
            let (socket, _) = receiver.accept().await?;
            let mut reader = BufReader::new(socket);
            let mut headers = String::new();
            while !headers.ends_with("\r\n\r\n") {
                if headers.len() > 4096 || reader.read_line(&mut headers).await? == 0 {
                    return Err(stale());
                }
            }
            assert!(headers.contains("allowed.invalid:"));
            reader
                .get_mut()
                .write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")
                .await
        };
        let until = Instant::now() + Duration::from_secs(5);
        timeout_at(until, async {
            let (status, ()) = tokio::try_join!(request("allowed.invalid"), allowed)?;
            assert!(status.starts_with("HTTP/1.1 204 "));
            let blocked = tokio::select! {
                result = request("blocked.invalid") => result?,
                _socket = receiver.accept() => return Err(stale()),
            };
            assert!(blocked.starts_with("HTTP/1.1 502 "));
            assert!(
                tokio::time::timeout(Duration::from_millis(100), receiver.accept())
                    .await
                    .is_err()
            );
            Ok(())
        })
        .await
        .map_err(|_elapsed| io::ErrorKind::TimedOut)?
    }

    const RULES: &[u8] = b"payload:\n  - 'blocked.invalid'\n";

    pub(in crate::kernel::supervisor) async fn start(
        home: &Path,
        supervisor: &Supervisor,
        mixed_port: u16,
    ) -> io::Result<(CoreData, Observation)> {
        start_profile(home, supervisor, mixed_port, None).await
    }

    pub(in crate::kernel::supervisor) async fn start_profile(
        home: &Path,
        supervisor: &Supervisor,
        mixed_port: u16,
        protected: Option<u16>,
    ) -> io::Result<(CoreData, Observation)> {
        start_fixture(home, supervisor, mixed_port, protected, None).await
    }

    /// Relaunch exactly the same checked file and selection database. No
    /// selector PUT is allowed before the caller inspects the new instance.
    pub(crate) async fn restart_switch_fixture(
        home: &Path,
        mut core: CoreData,
    ) -> io::Result<CoreData> {
        let original = Arc::clone(&core.applied().ok_or_else(stale)?.text);
        let kernel = Kernel::default();
        let exe = home.join(kernel.descriptor().primary_binary_name(Platform::current()));
        let launch = BundledLaunch::verify(home, &exe, &[], &|| true)?;
        assert!(fs::read(&launch.paths().rendered)? == original.delivered().as_bytes());
        core.take_process().ok_or_else(stale)?.terminate()?;
        let mut command = crate::kernel::launch::command(launch.run());
        command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let child = Supervisor::spawn(command)?;
        let (supervisor, _events) = Supervisor::channel();
        core.set_started_at(Some(std::time::Instant::now()));
        supervisor.register(
            &child,
            ProcessOwner::primary(core.instance_revision()),
            kernel,
            None,
        );
        let until = Instant::now() + Duration::from_secs(15);
        while !crate::kernel::control::ready::child_health(
            &child,
            core.last_port().ok_or_else(stale)?,
            core.last_secret(),
            core.last_proxy_endpoint(),
            Duration::from_secs(2),
        )
        .await
        {
            if Instant::now() >= until || child.try_wait()?.is_some() {
                return Err(stale());
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
        core.set_process(Some(child));
        core.set_speed_test_listener(None);
        let yaml = serde_yaml::from_str(original.delivered()).map_err(io::Error::other)?;
        core.record_applied(
            Some(original.as_ref().clone()),
            None,
            zephyr_kernel::RenderReport::default(),
            EffectiveDns::read(&yaml, false),
        );
        Ok(core)
    }

    pub(crate) async fn switch_fixture(
        home: &Path,
        blocked: u16,
        local_rule: bool,
        proxy_port: u16,
    ) -> io::Result<CoreData> {
        switch_fixture_at(
            home,
            blocked,
            local_rule,
            std::net::SocketAddrV4::new(std::net::Ipv4Addr::LOCALHOST, proxy_port),
        )
        .await
    }

    pub(crate) async fn switch_fixture_at(
        home: &Path,
        blocked: u16,
        local_rule: bool,
        proxy: std::net::SocketAddrV4,
    ) -> io::Result<CoreData> {
        let (supervisor, _events) = Supervisor::channel();
        let (core, previous) = start_fixture(
            home,
            &supervisor,
            0,
            Some(blocked),
            Some((local_rule, proxy)),
        )
        .await?;
        let until = Instant::now() + Duration::from_secs(5);
        select(previous.verified(), "DIRECT", until).await?;
        Ok(core)
    }

    async fn start_fixture(
        home: &Path,
        supervisor: &Supervisor,
        mixed_port: u16,
        protected: Option<u16>,
        switch: Option<(bool, std::net::SocketAddrV4)>,
    ) -> io::Result<(CoreData, Observation)> {
        let descriptor = Kernel::default().descriptor();
        let name = descriptor.primary_binary_name(Platform::current());
        let exe = home.join(name);
        let releases = PathBuf::from(std::env::var_os("ZEPHYR_RELEASE_DIR").ok_or_else(stale)?);
        fs::copy(releases.join(descriptor.kind.id()), &exe)?;
        let launch = BundledLaunch::verify(home, &exe, &[], &|| true)?;
        let mixed = TcpListener::bind(("127.0.0.1", mixed_port))?;
        let api = TcpListener::bind("127.0.0.1:0")?;
        let port = api.local_addr()?.port();
        let proxy = ProxyEndpoint::http(mixed.local_addr()?.port());
        let rules = RULES;
        let local = home.join("local.yaml");
        let switch_local_rule = switch.map(|(local, _)| local);
        let other = switch.map_or_else(
            || std::net::SocketAddrV4::new(std::net::Ipv4Addr::LOCALHOST, 1),
            |(_, endpoint)| endpoint,
        );
        let pins = if switch_local_rule == Some(false) {
            BTreeMap::new()
        } else {
            fs::write(&local, rules)?;
            BTreeMap::from([("local.yaml".to_owned(), Sha256::digest(rules).into())])
        };
        let credential = crate::core_manager::core::core_process::generate_secret();
        let (profile, secret, config) = if let Some(blocked) = protected {
            let secret = credential.as_str();
            let text = format!("external-controller: 127.0.0.1:{port}\nsecret: {secret}\nmixed-port: {}\nallow-lan: false\nprofile: {{store-selected: false}}\nmode: rule\nproxies: [{{name: Other, type: http, server: {}, port: {}}}]\nproxy-groups: [{{name: Route, type: select, proxies: [Other,DIRECT]}}]\nrule-providers: {{local: {{type: file, behavior: domain, path: ./local.yaml}}}}\nrules: ['RULE-SET,local,REJECT','DST-PORT,{blocked},REJECT','NETWORK,UDP,REJECT','MATCH,Route']\n", proxy.port, other.ip(), other.port());
            let profile = if switch_local_rule.is_some() {
                "test.yaml"
            } else {
                "test"
            };
            let delivery = if switch_local_rule == Some(true) {
                text.replace("store-selected: false", "store-selected: true")
            } else if switch_local_rule == Some(false) {
                text.lines()
                    .filter(|line| !line.starts_with("rule-providers:"))
                    .collect::<Vec<_>>()
                    .join("\n")
                    .replace("'RULE-SET,local,REJECT',", "")
            } else {
                text
            };
            (profile, secret, delivery)
        } else {
            let config = format!(
            "external-controller: 127.0.0.1:{port}\nsecret: fixture\nmixed-port: {}\nallow-lan: false\nprofile: {{store-selected: false}}\nmode: rule\nhosts: {{blocked.invalid: 127.0.0.1, allowed.invalid: 127.0.0.1}}\nproxy-providers: {{P: {{type: inline, payload: [{{name: Local, type: http, server: 127.0.0.1, port: 1}}]}}}}\nproxy-groups: [{{name: Route, type: select, use: [P], proxies: [REJECT]}}]\nrule-providers: {{local: {{type: file, behavior: domain, path: ./local.yaml}}}}\nrules: ['RULE-SET,local,REJECT','MATCH,DIRECT']\n",
            proxy.port
        );
            ("sample", "fixture", config)
        };
        let original = config;
        let config = if switch_local_rule.is_some() {
            let (runtime, controller, endpoint) =
                crate::core_manager::core::core_process::prepare_runtime_config(
                    &original, secret, None,
                )
                .ok_or_else(stale)?;
            assert_eq!((controller, endpoint), (port, Some(proxy)));
            runtime
        } else {
            original.clone()
        };
        fs::write(&launch.paths().rendered, &config)?;
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(&launch.paths().rendered, fs::Permissions::from_mode(0o600))?;
        let mut command = crate::kernel::launch::command(launch.run());
        command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        drop((api, mixed));
        let child = Supervisor::spawn(command)?;
        let mut core = CoreData::new();
        core.set_started_at(Some(std::time::Instant::now()));
        supervisor.register(
            &child,
            ProcessOwner::primary(core.instance_revision()),
            Kernel::default(),
            None,
        );
        core.set_process(Some(child));
        core.set_last_secret(secret.to_owned());
        core.set_last_custom_args(Some(Vec::new()));
        core.set_last_config_path(Some(profile.to_owned()));
        core.set_last_port(Some(port));
        core.set_last_proxy_endpoint(Some(proxy));
        core.set_confirmed_runtime_config(Some(config.clone()));
        assert!(Capture::read(&core).is_none());
        let mut text = if switch_local_rule.is_some() {
            let route = crate::speed_test::route_from_config(&config);
            assert!(route.group_owned && route.listener.is_some());
            core.set_speed_test_listener(route.listener);
            core.set_speed_test_group_owned(Some(route.group_owned));
            route.confirmed_config.ok_or_else(stale)?
        } else {
            AcceptedText::new(config.as_str())
        };
        text.profile = Some(Arc::new(ProfileSource {
            name: profile.to_owned(),
            original: if switch_local_rule.is_some() {
                original
            } else {
                "# preserved\r\nmode: rule\r\n".to_owned()
            },
        }));
        core.record_applied(
            Some(text),
            None,
            zephyr_kernel::RenderReport::default(),
            crate::kernel::state::EffectiveDns::default(),
        );
        core.set_last_config_path(Some("changed".to_owned()));
        assert!(Capture::read(&core).is_none());
        core.set_last_config_path(Some(profile.to_owned()));
        let verified = Capture::read(&core)
            .ok_or_else(stale)?
            .verify(home, &exe, &|| true)?;
        assert!(verified.current(&core));
        assert_eq!(verified.dependencies(&|| true)?, pins);
        // A reload of identical bytes on this process still invalidates an
        // observation. Reacquire authority before exercising retirement.
        let text = core.applied().ok_or_else(stale)?.text.as_ref().clone();
        let yaml = serde_yaml::from_str(&config).map_err(io::Error::other)?;
        core.record_applied(
            Some(text),
            None,
            zephyr_kernel::RenderReport::default(),
            EffectiveDns::read(&yaml, false),
        );
        assert!(!verified.current(&core));
        let verified = Capture::read(&core)
            .ok_or_else(stale)?
            .verify(home, &exe, &|| true)?;
        let until = Instant::now() + Duration::from_secs(45);
        let child = core.process().ok_or_else(stale)?;
        let observation = loop {
            if child.try_wait()?.is_some() {
                return Err(stale());
            }
            if let Some(sample) = verified.observe(Mode::Rule, until).await {
                // The independent child check opens fresh sockets. Retry both
                // checks together so an earlier observation cannot go stale.
                let remaining = until.saturating_duration_since(Instant::now());
                if crate::kernel::control::ready::child_health(
                    child,
                    port,
                    secret,
                    core.last_proxy_endpoint(),
                    remaining.min(Duration::from_secs(5)),
                )
                .await
                {
                    break sample;
                }
            }
            if Instant::now() >= until {
                return Err(io::ErrorKind::TimedOut.into());
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        };
        Ok((core, observation))
    }

    pub(in crate::kernel::supervisor) fn prior(
        observation: &Observation,
        root: &Path,
        key: &[u8; 32],
    ) -> io::Result<(
        Arc<crate::core_manager::core::session::RecoverySource>,
        SealedSnapshot,
    )> {
        use crate::core_manager::core::session::{RecoveryAccess, RecoverySource};
        let files = observation.verified.dependencies(&|| true)?;
        let (first, sealed) = observation.prepare(root, [1; 32], &files, key, [3; 16], &|| true)?;
        let snapshot = first.snapshot();
        let profile = Arc::clone(&observation.verified.capture.profile);
        let launch = Arc::clone(&observation.verified.launch);
        let dir = root.to_owned();
        let access = Access {
            elevated: false,
            first: std::sync::Mutex::new(Some(first)),
            project: Arc::new(|_, _| Err(stale())),
            authorize: Arc::new(move |b| {
                (b.snapshot == snapshot && b.host == [1; 32])
                    .then_some(())
                    .ok_or_else(stale)
            }),
            reopen: Arc::new(move |store, secret, old| {
                RecoveryIntent {
                    root: &dir,
                    launch: Arc::clone(&launch),
                    profile: Arc::clone(&profile),
                    host: [1; 32],
                    snapshot: old,
                }
                .reopen(store, secret, &|| true)
            }),
        };
        Ok((
            Arc::new(RecoverySource {
                snapshot,
                access: RecoveryAccess::Bundled(Arc::new(access)),
            }),
            sealed,
        ))
    }

    #[tokio::test]
    #[ignore = "requires isolated.sh --xvfb with the pinned baseline and limited tmpfs"]
    async fn official_candidate_check_preserves_the_live_config_and_stream() -> io::Result<()> {
        use super::super::extension_tests::{
            continuity::while_serving, preserved_stream, prove_stream,
        };
        use crate::kernel::launch::check_candidate;
        use io::ErrorKind::{Interrupted, InvalidData, StorageFull};

        // Never exercise ENOSPC in the normal temp directory or on a host volume.
        assert!(fs::read_to_string("/proc/self/mounts")?
            .lines()
            .any(|line| {
                line.strip_prefix("zephyr-candidate /mnt tmpfs ")
                    .is_some_and(|opts| opts.split(',').any(|opt| opt == "size=98304k"))
            }));
        let root = tempfile::tempdir_in("/mnt")?;
        let (supervisor, _events) = Supervisor::channel();
        let (mut core, observation) = start(root.path(), &supervisor, 0).await?;
        let run = core.run_ref().ok_or_else(stale)?;
        let verified = observation.verified();
        let proxy = verified.capture.proxy;
        let active = &verified.launch.paths().rendered;
        let bytes = fs::read(active)?;
        let stream = preserved_stream(proxy.port).await?;
        for (stage, expected) in [
            ("candidate-invalid", Some(InvalidData)),
            ("candidate-cancel", Some(Interrupted)),
            ("candidate-full", Some(StorageFull)),
            ("candidate-retry", None),
        ] {
            let exe = verified.launch.paths().exe.clone();
            let home = root.path().to_owned();
            let candidate = match expected {
                Some(InvalidData) => b"rules: [".to_vec(),
                Some(StorageFull) => vec![0; 96 * 1024 * 1024],
                _ => bytes.clone(),
            };
            let (result, polls) = while_serving(proxy.port, stage, async move {
                tokio::task::spawn_blocking(move || {
                    let polls = std::cell::Cell::new(0);
                    let result = check_candidate(&exe, &home, &[], &candidate, || {
                        polls.set(polls.get() + 1);
                        expected != Some(Interrupted) || polls.get() <= 2
                    });
                    (result, polls.get())
                })
                .await
            })
            .await??;
            assert_eq!(result.err().map(|e| e.kind()), expected, "{stage}");
            // The second poll precedes spawn, the third follows it.
            if expected == Some(StorageFull) {
                assert_eq!(polls, 1);
            } else if expected == Some(Interrupted) {
                assert_eq!(polls, 3);
            }
            assert_eq!(core.run_ref(), Some(run));
            assert!(fs::read(active)? == bytes);
            for entry in fs::read_dir(root.path())? {
                assert!(!entry?
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".zephyr-check-"));
            }
        }
        prove_stream(stream).await?;
        exercise_local_rule(proxy).await?;
        assert!(
            observation
                .reconfirm(Instant::now() + Duration::from_secs(5))
                .await
        );
        core.take_process().ok_or_else(stale)?.terminate()
    }

    #[tokio::test]
    #[ignore = "requires ZEPHYR_RELEASE_DIR with the official unpacked baseline"]
    async fn official_global_requires_the_requested_proxy_before_activation() -> io::Result<()> {
        use crate::kernel::control::{
            ClashApi,
            ModeRoute::{Global, Rule},
            RuleCarry,
        };
        let root = tempfile::tempdir()?;
        let (supervisor, _events) = Supervisor::channel();
        let (mut core, previous) = start_profile(root.path(), &supervisor, 0, Some(1)).await?;
        let text = Arc::clone(&previous.verified().capture.text);
        let port = core.last_port().ok_or_else(stale)?;
        let peer = core
            .process()
            .ok_or_else(stale)?
            .primary_peer(core.run_ref().ok_or_else(stale)?);
        let secret = core.last_secret().to_owned();
        tokio::task::spawn_blocking(move || -> io::Result<()> {
            let api = ClashApi::new(port, &secret);
            let writer = crate::kernel::control::Writer::new(api, &peer, &|| true);
            let client = reqwest::blocking::Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(Duration::from_secs(2))
                .build()
                .map_err(io::Error::other)?;
            let changed = std::cell::Cell::new(false);
            let record = || changed.set(true);
            // The implicit GLOBAL starts at DIRECT. Revocation after the
            // first GET must also leave this selector untouched.
            assert!(writer
                .prepare_selection(text.delivered(), Global(None), record)
                .is_err());
            let revoked = std::sync::atomic::AtomicBool::new(false);
            let active = || !revoked.swap(true, std::sync::atomic::Ordering::Relaxed);
            assert!(crate::kernel::control::Writer::new(api, &peer, &active)
                .prepare_selection(text.delivered(), Global(Some("Other")), record)
                .is_err());
            assert!(!changed.get());
            assert!(writer
                .prepare_selection(text.delivered(), Global(None), record)
                .is_err());
            // Another valid proxy path wins after the PUT. Even though both
            // lead to Other, a different selected group is not confirmation.
            let replaced = std::cell::Cell::new(false);
            let replace = || {
                replaced.set(
                    api.request_blocking(&client, &ClashRequest::select("GLOBAL", "Route"))
                        .send()
                        .is_ok_and(|r| r.status().is_success()),
                );
            };
            assert!(writer
                .prepare_selection(text.delivered(), Global(Some("Other")), replace)
                .is_err());
            assert!(replaced.get());
            writer
                .prepare_selection(text.delivered(), Global(None), record)
                .map_err(io::Error::other)?;
            writer
                .prepare_selection(text.delivered(), Global(Some("Other")), record)
                .map_err(io::Error::other)?;
            let mut carry = RuleCarry {
                group: "Route".to_owned(),
                previous: "Other".to_owned(),
                target: "Other".to_owned(),
            };
            let reset = || {
                assert!(api
                    .request_blocking(&client, &ClashRequest::select("Route", "DIRECT"))
                    .send()
                    .is_ok_and(|r| r.status().is_success()));
            };
            reset();
            assert!(writer
                .prepare_selection(text.delivered(), Rule(&carry), record)
                .is_err());
            carry.previous = "DIRECT".to_owned();
            assert!(writer
                .prepare_selection(text.delivered(), Rule(&carry), reset)
                .is_err());
            writer
                .prepare_selection(text.delivered(), Rule(&carry), record)
                .map_err(io::Error::other)?;
            Ok(())
        })
        .await
        .map_err(io::Error::other)??;
        let ready = previous
            .verified()
            .observe(Mode::Rule, Instant::now() + Duration::from_secs(3))
            .await
            .ok_or_else(stale)?;
        assert_eq!(ready.choices.selected("GLOBAL"), Some("Other"));
        assert_eq!(ready.choices.selected("Route"), Some("Other"));
        core.take_process().ok_or_else(stale)?.terminate()
    }

    #[tokio::test]
    #[ignore = "requires ZEPHYR_RELEASE_DIR with the official unpacked baseline"]
    async fn official_primary_requires_exact_accepted_generation() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let home = root.path();
        let (supervisor, _events) = Supervisor::channel();
        let (mut core, observation) = start(home, &supervisor, 0).await?;
        let verified = observation.verified().clone();
        let launch = &verified.launch;
        let exe = &launch.paths().exe;
        let port = verified.capture.port;
        let proxy = verified.capture.proxy;
        let config = verified.capture.text.delivered();
        let local = home.join("local.yaml");
        let rules = RULES;
        let pins = verified.dependencies(&|| true)?;
        let until = Instant::now() + Duration::from_secs(45);
        assert_eq!(observation.facts.endpoint, Fact::Observed(Some(proxy)));
        exercise_local_rule(proxy).await?;
        assert_eq!(observation.choices.selected("Route"), Some("REJECT"));
        assert!(observation.reconfirm(until).await);
        select(&verified, "Local", until).await?;
        assert!(!observation.reconfirm(until).await);
        let changed = verified
            .observe(Mode::Rule, until)
            .await
            .ok_or_else(stale)?;
        assert_eq!(changed.choices.selected("Route"), Some("Local"));
        select(&verified, "REJECT", until).await?;
        assert!(observation.reconfirm(until).await);
        assert!(verified.observe(Mode::Direct, until).await.is_none());
        select(&verified, "Local", until).await?;
        let capture = &verified.capture;
        ready::write_primary(
            &capture.peer,
            port,
            &capture.secret,
            &ClashRequest::patch_mode("global"),
            until,
            || true,
        )
        .await
        .ok_or_else(stale)?;
        let observation = verified
            .observe(Mode::Global, until)
            .await
            .ok_or_else(stale)?;
        assert_eq!(observation.choices.selected("Route"), Some("Local"));
        fs::write(&launch.paths().rendered, "mode: direct")?;
        let staging = tempfile::tempdir()?;
        let seal =
            || observation.prepare(staging.path(), [1; 32], &pins, &[2; 32], [3; 16], &|| true);
        let (fallback, sealed) = seal()?;
        let mut store = Store::acquire(staging.path())?;
        let target = Snapshot {
            id: [4; 16],
            run: zephyr_kernel::recovery::Run {
                instance: fallback.snapshot().run.instance + 2,
                ..fallback.snapshot().run
            },
        };
        let change = zephyr_kernel::recovery::Change {
            operation: 1,
            target,
        };
        let next = SealedSnapshot::seal(&[2; 32], target.id, vec![1])?;
        store.reserve(
            &store.read()?,
            change,
            Some(fallback.snapshot()),
            &[sealed, next],
        )?;
        assert!(fallback.verify_reserved(&store, &[1; 32]).is_err());
        let files = fallback.verify_reserved(&store, &[2; 32])?;
        files.confirm()?;
        assert_eq!(
            fs::read_to_string(&launch.paths().rendered)?,
            "mode: direct"
        );
        fs::remove_file(&launch.paths().rendered)?;
        let mut standby = fallback.bind(&store, &[2; 32], &|| true)?;
        assert!(require_vacant(standby.delivery.paths()).is_err());
        assert!(!launch.paths().rendered.try_exists()?);
        assert!(standby.admit(None).is_err());
        standby.admit(core.process().and_then(ManagedChild::identity))?;
        for change in 0..3 {
            match change {
                0 => fs::write(&local, b"payload: []")?,
                1 => {
                    fs::rename(&local, home.join("retired.yaml"))?;
                    fs::write(&local, rules)?;
                }
                _ => fs::remove_file(&local)?,
            }
            assert!(standby.confirm().is_err());
            assert!(verified.current(&core));
            fs::write(&local, rules)?;
            let (fresh, _) = seal()?;
            standby = fresh.bind(&store, &[2; 32], &|| true)?;
        }
        assert!(observation.reconfirm(until).await);
        core.set_last_custom_args(Some(vec!["-m".to_owned()]));
        assert!(!verified.current(&core));
        core.set_last_custom_args(Some(Vec::new()));
        let previous_slot = std::sync::Mutex::new(core);
        let mut retiring = crate::core_manager::core::session::NativeOwner::capture_bundled(
            &previous_slot,
            &verified,
            standby.binding.snapshot,
            &|| false,
            &|_| Ok(()),
        )?;
        let applied = store.update(&store.read()?, |j| {
            j.apply(change, Some(standby.binding.snapshot))
        })?;
        let transition = applied.active().ok_or_else(stale)?;
        let mut wrong = *transition;
        wrong.displaced = None;
        assert!(retiring.retire(&wrong).is_err());
        assert!(verified.current(&*previous_slot.lock().map_err(|_lock| stale())?));
        retiring.retire(transition)?;
        assert!(retiring.snapshot().is_none());
        require_vacant(standby.delivery.paths())?;
        assert!(previous_slot
            .lock()
            .map_err(|_lock| stale())?
            .process()
            .is_none());
        standby.admit(None)?;
        let conflict = std::net::UdpSocket::bind(("127.0.0.1", proxy.port))?;
        assert_eq!(
            standby.admit(None).err().map(|e| e.kind()),
            Some(io::ErrorKind::AddrInUse)
        );
        drop(conflict);
        assert!(seal().is_err());
        assert!(select(&verified, "Local", until).await.is_err());
        assert!(verified.observe(Mode::Rule, until).await.is_none());
        // Discard the standby and reopen the writer and launch from disk.
        // A different host, subscription or draft must block recovery.
        let snapshot = standby.binding.snapshot;
        assert!(BundledImage::identifies(&store, &[2; 32], snapshot.id)?);
        assert!(!BundledImage::identifies(&store, &[2; 32], target.id)?);
        assert!(BundledImage::identifies(&store, &[1; 32], snapshot.id).is_err());
        drop(standby);
        drop(store);
        let mut reopened = Store::acquire(staging.path())?;
        let current_launch = Arc::new(BundledLaunch::verify(home, exe, &[], &|| true)?);
        let reopen = |host, profile| {
            RecoveryIntent {
                root: staging.path(),
                launch: Arc::clone(&current_launch),
                profile,
                host,
                snapshot,
            }
            .reopen(&reopened, &[2; 32], &|| true)
        };
        let source = || Arc::clone(&capture.profile);
        assert!(reopen([9; 32], source()).is_err());
        assert!(reopen(
            [1; 32],
            Arc::new(ProfileSource {
                name: capture.profile.name.clone(),
                original: "changed".to_owned(),
            })
        )
        .is_err());
        fs::write(&launch.paths().rendered, "new draft")?;
        assert!(reopen([1; 32], source()).is_err());
        assert_eq!(fs::read_to_string(&launch.paths().rendered)?, "new draft");
        fs::remove_file(&launch.paths().rendered)?;
        fs::write(&local, b"payload:\n  - 'allowed.invalid'\n")?;
        assert!(reopen([1; 32], source()).is_err());
        fs::remove_file(&local)?;
        let missing = reopen([1; 32], source())?;
        assert!(!local.try_exists()?);
        fs::write(&local, b"new draft")?;
        assert!(missing.confirm().is_err());
        assert_eq!(fs::read(&local)?, b"new draft");
        fs::remove_file(&local)?;
        let mut standby = reopen([1; 32], source())?;
        assert!(!local.try_exists()?);
        assert_eq!(standby.text.delivered(), config);
        let restored = tokio::task::spawn_blocking(move || {
            let owner = ProcessOwner {
                operation: change.operation,
                ..ProcessOwner::primary(target.run.instance + 1)
            };
            let rollback = Rollback {
                store: &mut reopened,
                expected: &applied,
                owner,
                supervisor: &supervisor,
            };
            let slot = std::sync::Mutex::new(CoreData::new());
            let checks = std::cell::Cell::new(0);
            let changing = |_: &Binding| {
                checks.set(checks.get() + 1);
                network::invalidate();
                Ok(())
            };
            let busy = crate::core_manager::core::session::SessionOwner::<Restored>::capture(
                &slot,
                0,
                &|| false,
                &changing,
            )?;
            let original = standby.network;
            assert!(standby.admit_rollback(&busy, &|| false).is_err());
            assert_eq!(checks.get(), 0);
            assert!(standby.admit_rollback(&busy, &|| true).is_err());
            assert_eq!(checks.get(), 3);
            assert_eq!(standby.network, original);
            assert!(slot.lock().map_err(|_lock| stale())?.process().is_none());
            standby.revalidate_rollback(None, &|| true)?;
            checks.set(0);
            let allowed = |binding: &Binding| {
                assert_eq!(binding.snapshot, snapshot);
                checks.set(checks.get() + 1);
                // After the initial authorization, replay the failed device
                // add, then a late delete during the first revalidation.
                if matches!(checks.get(), 2 | 3) {
                    network::invalidate();
                }
                (binding.host == [1; 32]).then_some(()).ok_or_else(stale)
            };
            let mut host = crate::core_manager::core::session::SessionOwner::<Restored>::capture(
                &slot,
                0,
                &|| false,
                &allowed,
            )?;
            let live = rollback
                .bundled(standby, &mut host, false)
                .map_err(|_failure| stale())?;
            assert!(checks.get() >= 4);
            assert_eq!(live.snapshot.id, snapshot.id);
            assert_ne!(live.snapshot.run, snapshot.run);
            assert_eq!(live.network, network::revision());
            assert_eq!(live.facts.mode, Fact::Kernel(Mode::Global));
            assert!(reopened.require_retired().is_err());
            assert_eq!(
                reopened
                    .read()?
                    .active()
                    .and_then(zephyr_kernel::recovery::Transition::current),
                Some(live.snapshot)
            );
            host.publish_with(live, ())?;
            let mut published = slot.into_inner().map_err(|_lock| stale())?;
            assert!(published.extension_session().is_none());
            assert_eq!(published.run_ref(), Some(owner.run));
            assert!(Capture::read(&published).is_some());
            assert_eq!(published.last_config_path(), Some("sample"));
            assert_eq!(published.last_proxy_endpoint(), Some(proxy));
            Ok::<_, io::Error>((published.take_process().ok_or_else(stale)?, owner))
        })
        .await
        .map_err(io::Error::other)??;
        let (restored_child, restored_owner) = restored;
        assert_eq!(fs::read(&local)?, rules);
        assert_eq!(fs::read_to_string(&launch.paths().rendered)?, config);
        // The snapshot intentionally restores Global. Prove the rule set
        // still governs traffic after returning to Rule on that same child.
        let peer = restored_child.primary_peer(restored_owner.run);
        ready::write_primary(
            &peer,
            port,
            "fixture",
            &ClashRequest::patch_mode("rule"),
            Instant::now() + Duration::from_secs(2),
            || true,
        )
        .await
        .ok_or_else(stale)?;
        exercise_local_rule(proxy).await?;
        restored_child.terminate()
    }
}
