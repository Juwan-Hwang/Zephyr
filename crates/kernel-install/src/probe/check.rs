//! One isolated, byte-bound self-check. Keep the checked directory and build
//! lease alive together so launch can use the same working directory.
#[cfg(feature = "singbox")]
mod cache;
#[cfg(feature = "singbox")]
pub(crate) use cache::CacheGuard;
#[cfg(feature = "singbox")]
pub use cache::{BundledPool, BundledWriter};
#[cfg(all(target_os = "linux", feature = "singbox"))]
pub(super) mod signal;
use super::{check_active, permissions_with, run, ProbedBuild, PROBE_TIMEOUT};
use crate::{admission::Pass, invalid, private_workspace};
use sha2::{Digest as _, Sha256};
use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::{self, Read as _},
    path::{Path, PathBuf},
    sync::{Arc, Weak},
};
use tempfile::TempDir;
use zephyr_kernel::{BuildIdentity, KernelKind, NativeConfig};

pub(crate) const MAX_DEPENDENCIES: usize = 256;
pub(crate) const MAX_TOTAL: u64 = 128 * 1024 * 1024;

#[derive(Clone)]
struct BoundFile {
    len: u64,
    digest: [u8; 32],
}

impl BoundFile {
    fn create(path: &Path, bytes: &[u8]) -> io::Result<Self> {
        crate::write_new_private_file(path, bytes)?;
        Ok(Self {
            len: bytes.len() as u64,
            digest: Sha256::digest(bytes).into(),
        })
    }

    fn verify(&self, path: &Path, pass: Pass<'_>) -> io::Result<()> {
        let meta = path.symlink_metadata()?;
        if !meta.is_file() || meta.len() != self.len {
            return Err(invalid());
        }
        let file = File::open(path)?;
        #[cfg(windows)]
        crate::windows::verify_file(&file)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt as _;
            let actual = file.metadata()?;
            if actual.ino() != meta.ino()
                || actual.dev() != meta.dev()
                || actual.nlink() != 1
                || actual.mode() & 0o7777 != 0o600
            {
                return Err(invalid());
            }
        }
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(invalid)?;
        if !pass.needs_digest(name, &file)? {
            return Ok(());
        }
        let mut hash = Sha256::new();
        let mut reader = file.take(self.len + 1);
        let mut buffer = [0; 8192];
        loop {
            let n = reader.read(&mut buffer)?;
            if n == 0 {
                break;
            }
            #[cfg(test)]
            crate::admission::HASHED.set(crate::admission::HASHED.get() + n as u64);
            hash.update(buffer.get(..n).ok_or_else(invalid)?);
        }
        if reader.limit() != 1 || <[u8; 32]>::from(hash.finalize()) != self.digest {
            return Err(invalid());
        }
        Ok(())
    }
}

pub(crate) struct Workspace {
    #[cfg(windows)]
    protected: crate::windows::PrivateDirectory,
    outer: TempDir,
}

impl Workspace {
    fn new(parent: &Path) -> io::Result<Self> {
        Self::with_prefix(parent, ".candidate-")
    }

    pub(crate) fn with_prefix(parent: &Path, prefix: &str) -> io::Result<Self> {
        let outer = private_workspace(parent, prefix)?;
        Ok(Self {
            #[cfg(windows)]
            protected: crate::windows::PrivateDirectory::create(outer.path())?,
            outer,
        })
    }

    pub(crate) fn path(&self) -> &Path {
        #[cfg(windows)]
        {
            self.protected.path()
        }
        #[cfg(not(windows))]
        self.outer.path()
    }

    pub(crate) fn close(self) -> io::Result<()> {
        #[cfg(windows)]
        drop(self.protected);
        self.outer.close()
    }
}

struct Candidate {
    directory: Arc<Workspace>,
    config: BoundFile,
    filename: &'static str,
    dependencies: BTreeMap<String, BoundFile>,
}

impl Candidate {
    fn native(
        parent: &Path,
        config: &NativeConfig<'_>,
        approved: &BTreeMap<String, &[u8]>,
    ) -> io::Result<Self> {
        if approved.len() > MAX_DEPENDENCIES || !config.dependencies().iter().eq(approved.keys()) {
            return Err(invalid());
        }
        Self::write(parent, config.kind(), config.bytes(), approved)
    }

    fn write(
        parent: &Path,
        kind: KernelKind,
        config: &[u8],
        approved: &BTreeMap<String, &[u8]>,
    ) -> io::Result<Self> {
        let spec = kind.extension_probe().ok_or_else(invalid)?;
        if approved.len() > MAX_DEPENDENCIES || config.is_empty() {
            return Err(invalid());
        }
        let directory = Arc::new(Workspace::new(parent)?);
        let mut remaining = MAX_TOTAL;
        let mut dependencies = BTreeMap::new();
        for (name, bytes) in approved {
            if bytes.is_empty()
                || name.contains(['/', '\\', ':'])
                || matches!(name.as_str(), "" | "." | "..")
            {
                return Err(invalid());
            }
            remaining = remaining
                .checked_sub(bytes.len() as u64)
                .ok_or_else(invalid)?;
            dependencies.insert(
                name.clone(),
                BoundFile::create(&directory.path().join(name), bytes)?,
            );
        }
        let file = BoundFile::create(&directory.path().join(spec.filename), config)?;
        Ok(Self {
            directory,
            config: file,
            filename: spec.filename,
            dependencies,
        })
    }

    fn verify(&self) -> io::Result<()> {
        self.verify_with(Pass::Full)
    }

    fn hold_files(&self) -> io::Result<crate::AdmissionFiles> {
        let dependencies = self
            .dependencies
            .iter()
            .map(|(name, file)| (name.as_str(), file.digest));
        let pins = std::iter::once((self.filename, self.config.digest)).chain(dependencies);
        crate::AdmissionFiles::directory(self.directory.path(), pins)
    }

    fn verify_with(&self, pass: Pass<'_>) -> io::Result<()> {
        #[cfg(windows)]
        self.directory.protected.verify()?;
        let dir = self.directory.path();
        let meta = dir.symlink_metadata()?;
        if !meta.is_dir() || fs::read_dir(dir)?.count() != self.dependencies.len() + 1 {
            return Err(invalid());
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt as _;
            if meta.mode() & 0o7777 != 0o700 {
                return Err(invalid());
            }
        }
        self.config.verify(&dir.join(self.filename), pass)?;
        for (name, file) in &self.dependencies {
            file.verify(&dir.join(name), pass)?;
        }
        Ok(())
    }
}

/// Not serializable or clonable. A signal-only plan cannot create this value.
pub struct CheckedConfig {
    probed: ProbedBuild,
    policy: CheckPolicy,
    native_probes: Vec<zephyr_kernel::control::ProxyEndpoint>,
    #[cfg(feature = "singbox")]
    guard: Option<std::sync::Arc<CacheGuard>>,
    #[cfg(feature = "singbox")]
    pool: Option<[u8; 5]>,
    #[cfg(feature = "singbox")]
    database: Option<String>,
    #[cfg(feature = "singbox")]
    binding: Option<cache::Binding>,
    // Sole owner of the launch pins. Release deny-delete handles before the
    // database and TempDir on cancellation, spawn failure or abandonment.
    launch: Option<Arc<LaunchPins>>,
    // Release any deny-delete database handle before TempDir cleanup.
    candidate: Candidate,
}

struct LaunchPins {
    files: [crate::AdmissionFiles; 2],
    // A concurrent short check must release deny-delete handles before the
    // final directory guard, even if the candidate is cancelled mid-check.
    _directory: Arc<Workspace>,
}

impl LaunchPins {
    fn confirm(&self) -> io::Result<()> {
        self.files
            .iter()
            .try_for_each(crate::AdmissionFiles::confirm)
    }
}

/// A short check for the exact delivery. Cannot be used to start a process
/// or to retain deny-delete handles after the owner abandons the candidate.
pub struct LaunchCheck(Weak<LaunchPins>);

impl LaunchCheck {
    pub fn confirm(&self) -> io::Result<()> {
        self.0.upgrade().ok_or_else(invalid)?.confirm()
    }
}

/// Keep exclusive write authority with the supervised process. A pending
/// signal may pin a receipt beyond process exit, never the writer lock.
#[must_use]
pub struct RuntimeLease(Option<Arc<File>>);

impl RuntimeLease {
    #[must_use]
    pub const fn holds_database(&self) -> bool {
        self.0.is_some()
    }
}

impl Drop for RuntimeLease {
    fn drop(&mut self) {
        if let Some(file) = &self.0 {
            let _ = file.unlock();
        }
    }
}

#[derive(Clone, Copy)]
enum CheckPolicy {
    Native,
    #[cfg(feature = "xray")]
    Xray,
    #[cfg(feature = "singbox")]
    Helper,
    #[cfg(feature = "singbox")]
    Managed,
}

#[cfg(feature = "singbox")]
#[derive(Debug)]
struct CacheUnavailable;

#[cfg(feature = "singbox")]
impl std::fmt::Display for CacheUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("private address cache unavailable")
    }
}

#[cfg(feature = "singbox")]
impl std::error::Error for CacheUnavailable {}

#[cfg(feature = "singbox")]
fn require_cache(result: io::Result<()>) -> io::Result<()> {
    result.map_err(|_error| io::Error::other(CacheUnavailable))
}

impl CheckedConfig {
    /// The socket address and static choices are part of the final bytes.
    /// A check for another endpoint cannot authorize this process.
    #[cfg(feature = "xray")]
    #[must_use]
    pub fn checked_xray(&self, config: &zephyr_kernel::xray::render::Audited) -> bool {
        matches!(self.policy, CheckPolicy::Xray)
            && self.candidate.dependencies.is_empty()
            && config.build() == self.probed.evidence.features()
            && self.candidate.config.digest == <[u8; 32]>::from(Sha256::digest(config.bytes()))
    }

    #[cfg(feature = "singbox")]
    #[must_use]
    pub const fn is_helper(&self) -> bool {
        matches!(self.policy, CheckPolicy::Helper)
    }

    /// A helper receipt never authorizes a primary, unmanaged run or HUP.
    #[cfg(feature = "singbox")]
    #[must_use]
    pub fn checked_helper(&self, plan: &zephyr_kernel::bridge::BridgePlan) -> bool {
        self.is_helper()
            && self.candidate.dependencies.is_empty()
            && self.candidate.config.digest == <[u8; 32]>::from(Sha256::digest(plan.helper()))
            && self.probed.evidence.features() == plan.build()
    }

    /// Repeat the exact external check on demand, reusing only the immutable
    /// helper document and the probe evidence for this build. No lifecycle
    /// lock is crossed here. The supervisor runs a second full digest and
    /// privilege check in `run_command` immediately before every spawn.
    #[cfg(feature = "singbox")]
    pub fn renew_helper(
        &self,
        plan: &zephyr_kernel::bridge::BridgePlan,
        source: &str,
        active: &dyn Fn() -> bool,
    ) -> io::Result<Self> {
        check_active(active)?;
        if !self.checked_helper(plan) || !plan.matches(source, plan.build()) {
            return Err(invalid());
        }
        let build = &self.probed.build;
        let spec = build
            .identity()
            .kind
            .extension_probe()
            .ok_or_else(invalid)?;
        let lease =
            crate::lease::acquire(&build.root.join(build.identity().kind.id()), &build.plan)?;
        self.verify()?;
        check_active(active)?;
        run(
            &build.executable().canonicalize()?,
            self.working_directory(),
            spec.check_args,
            PROBE_TIMEOUT,
            active,
        )?;
        check_active(active)?;
        self.candidate.verify()?;
        Ok(Self {
            probed: ProbedBuild {
                build: crate::VerifiedBuild {
                    root: build.root.clone(),
                    _lease: lease,
                    dir: build.dir.clone(),
                    plan: build.plan.clone(),
                    identity: build.identity.clone(),
                },
                evidence: self.probed.evidence.clone(),
            },
            policy: CheckPolicy::Helper,
            native_probes: Vec::new(),
            guard: None,
            pool: None,
            database: None,
            binding: None,
            launch: None,
            candidate: Candidate {
                directory: Arc::clone(&self.candidate.directory),
                filename: self.candidate.filename,
                config: self.candidate.config.clone(),
                dependencies: BTreeMap::new(),
            },
        })
    }

    #[cfg(feature = "singbox")]
    #[must_use]
    pub fn cache_unavailable(error: &io::Error) -> bool {
        matches!(error.get_ref(), Some(cause) if cause.is::<CacheUnavailable>())
    }

    /// Some(empty) is a native run without a safe local protocol probe.
    /// A managed run must instead use authenticated generation evidence.
    #[must_use]
    pub fn native_probes(&self) -> Option<&[zephyr_kernel::control::ProxyEndpoint]> {
        matches!(self.policy, CheckPolicy::Native).then_some(self.native_probes.as_slice())
    }

    pub(crate) fn checked_native(
        &self,
        source: &[u8],
        files: &BTreeMap<String, Vec<u8>>,
    ) -> io::Result<&crate::VerifiedBuild> {
        if !matches!(self.policy, CheckPolicy::Native)
            || self.candidate.config.digest != <[u8; 32]>::from(Sha256::digest(source))
            || self.candidate.dependencies.len() != files.len()
            || !self.candidate.dependencies.iter().all(|(name, file)| {
                files
                    .get(name)
                    .is_some_and(|bytes| file.digest == <[u8; 32]>::from(Sha256::digest(bytes)))
            })
        {
            return Err(invalid());
        }
        Ok(&self.probed.build)
    }

    /// Match the original external self-check, including the control secret
    /// and every attachment. Only valid for initial launch, never after HUP.
    #[cfg(feature = "singbox")]
    #[must_use]
    pub fn checked_managed(&self, config: &zephyr_kernel::managed::AuditedConfig) -> bool {
        matches!(self.policy, CheckPolicy::Managed)
            && self.pool == config.fake_ip_pool()
            && self.database.as_deref() == config.fake_ip_database()
            && config.build() == self.probed.evidence.features()
            && self.candidate.config.digest == <[u8; 32]>::from(Sha256::digest(config.bytes()))
            && self.candidate.dependencies.len() == config.files().len()
            && self.candidate.dependencies.iter().all(|(name, file)| {
                config
                    .files()
                    .get(name)
                    .is_some_and(|bytes| file.digest == <[u8; 32]>::from(Sha256::digest(bytes)))
            })
    }

    #[cfg(all(feature = "xray", feature = "singbox"))]
    pub(crate) fn routed_build(
        &self,
        config: &zephyr_kernel::xray::render::Audited,
    ) -> io::Result<&ProbedBuild> {
        if !self.checked_xray(config) {
            return Err(invalid());
        }
        self.probed.verify_check_build(self.policy)?;
        Ok(&self.probed)
    }

    #[cfg(feature = "singbox")]
    pub(crate) fn managed_build(
        &self,
        config: &zephyr_kernel::managed::AuditedConfig,
    ) -> io::Result<&ProbedBuild> {
        if !self.checked_managed(config) {
            return Err(invalid());
        }
        self.probed.verify_check_build(self.policy)?;
        Ok(&self.probed)
    }

    /// Retain the actual checked file pins independently of a release tag.
    #[must_use]
    pub fn receipt(&self) -> crate::BuildReceipt {
        self.probed.build.receipt()
    }

    #[must_use]
    pub const fn identity(&self) -> &BuildIdentity {
        self.probed.build.identity()
    }

    #[must_use]
    pub fn working_directory(&self) -> &Path {
        self.candidate.directory.path()
    }

    #[must_use]
    pub fn path(&self) -> PathBuf {
        self.working_directory().join(self.candidate.filename)
    }

    #[must_use]
    pub fn rendered_sha256(&self) -> String {
        hex::encode(self.candidate.config.digest)
    }

    /// Bind ordered relative filenames and contents with explicit boundaries.
    #[must_use]
    pub fn dependencies_sha256(&self) -> String {
        let mut hash = Sha256::new();
        hash.update(b"zephyr/native/dependencies/v1");
        for (name, file) in &self.candidate.dependencies {
            hash.update((name.len() as u64).to_be_bytes());
            hash.update(name.as_bytes());
            hash.update(file.digest);
        }
        hex::encode(hash.finalize())
    }

    /// A native profile revision includes the exact main document, comments
    /// and all approved relative dependency names and bytes. It never serves
    /// as proof that the current filesystem still contains those bytes.
    #[must_use]
    pub fn native_revision(&self) -> Option<[u8; 32]> {
        self.native_probes()?;
        Some(
            Sha256::new()
                .chain_update(b"zephyr/native/profile/v1")
                .chain_update(self.candidate.config.digest)
                .chain_update(self.dependencies_sha256())
                .finalize()
                .into(),
        )
    }

    /// Bind one primary process to the installation, across all versions.
    /// Helpers and probes must not occupy this slot.
    pub fn primary_command(&mut self) -> io::Result<(std::process::Command, RuntimeLease)> {
        #[cfg(feature = "singbox")]
        if self.is_helper() {
            return Err(invalid());
        }
        let input = crate::recovery::primary_input(&self.probed.build.root)?;
        let (mut command, writer) = self.run_command()?;
        command.stdin(input);
        Ok((command, writer))
    }

    /// The privileged host resolves this installation independently from
    /// the caller token. Never infer it from the candidate's working directory.
    #[cfg(any(windows, target_os = "macos"))]
    #[must_use]
    pub fn installation_root(&self) -> &Path {
        &self.probed.build.root
    }

    /// Only the ordinary GUI reads the executable for Darwin host staging.
    #[cfg(target_os = "macos")]
    #[must_use]
    pub fn host_executable(&self) -> PathBuf {
        self.probed.build.executable()
    }

    /// Construct only the adapter's exact invocation. The supervisor must
    /// keep this receipt alive for the child lifetime, including readiness
    /// and shutdown. A pending signal has no launch authority.
    pub fn run_command(&mut self) -> io::Result<(std::process::Command, RuntimeLease)> {
        use std::process::Stdio;
        if let Some(pins) = &self.launch {
            let [build, candidate] = &pins.files;
            self.verify_with(build.launch_pass()?, candidate.launch_pass()?)?;
            pins.confirm()?;
        } else {
            self.verify()?;
        }
        let spec = self.identity().kind.extension_probe().ok_or_else(invalid)?;
        let mut command = super::isolated_command(
            &self.probed.build.executable().canonicalize()?,
            self.working_directory(),
            spec.run_args,
        );
        // Unfiltered extension output can contain entire user configuration.
        command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        #[cfg(feature = "singbox")]
        if self.is_helper() {
            command.stdin(crate::recovery::helper_input(&self.probed.build.root)?);
        }
        #[cfg(feature = "singbox")]
        let lease = if let Some(pool) = self.pool {
            let root = &self.probed.build.root;
            if let Some(name) = self.database.as_deref() {
                let (binding, lease) =
                    cache::Binding::attach(root, self.working_directory(), name)?;
                self.binding = Some(binding);
                lease
            } else {
                require_cache(cache::compatible(root, pool, None))?;
                RuntimeLease(None)
            }
        } else {
            RuntimeLease(None)
        };
        #[cfg(not(feature = "singbox"))]
        let lease = RuntimeLease(None);
        Ok((command, lease))
    }

    /// The supervisor calls this on the actual process creator thread.
    /// A discarded command or a closed creator queue never allocates a pool.
    pub fn spawn_prepared(
        &self,
        command: &mut std::process::Command,
    ) -> io::Result<std::process::Child> {
        #[cfg(feature = "singbox")]
        if let Some(pool) = self.pool {
            if self.database.is_some() {
                let binding = self.binding.as_ref().ok_or_else(invalid)?;
                return binding.spawn(|| command.spawn());
            }
            let root = &self.probed.build.root;
            return cache::start_transient(root, pool, || command.spawn());
        }
        command.spawn()
    }

    /// Only the supervisor which reaped a clean exit can seal the previous
    /// mappings. A failed checkpoint leaves the range unavailable for reuse.
    #[cfg(feature = "singbox")]
    pub fn finish_runtime_cache(&self, lease: &RuntimeLease) -> io::Result<()> {
        if let Some(binding) = &self.binding {
            binding.finish(lease)?;
        }
        Ok(())
    }

    /// Recheck after waiting for lifecycle admission. Another plan may
    /// have created a database after this candidate passed its self-check.
    #[allow(clippy::missing_const_for_fn)]
    pub fn verify_cache_policy(&self) -> io::Result<()> {
        #[cfg(feature = "singbox")]
        if let Some(guard) = &self.guard {
            require_cache(guard.confirm())?;
        }
        Ok(())
    }

    /// Verify that the process still sees the same private database inode.
    #[cfg(feature = "singbox")]
    pub fn verify_runtime_cache(&self) -> io::Result<()> {
        match (&self.database, &self.binding) {
            (Some(_), Some(binding)) => binding.verify(),
            (None, None) => Ok(()),
            _ => Err(invalid()),
        }
    }

    /// Capture every path before the full hash and privilege pass, then
    /// confirm the same versions after waiting for lifecycle admission.
    pub fn verify_for_admission(&mut self) -> io::Result<LaunchCheck> {
        self.launch = None;
        let build = self.probed.build.hold_files()?;
        let held = self.candidate.hold_files()?;
        #[cfg(feature = "singbox")]
        let candidate = held.with_cache(self.guard.clone());
        #[cfg(not(feature = "singbox"))]
        let candidate = held;
        self.verify_with(Pass::Capture(&build), Pass::Capture(&candidate))?;
        build.confirm()?;
        candidate.confirm()?;
        let launch = Arc::new(LaunchPins {
            files: [build, candidate],
            _directory: Arc::clone(&self.candidate.directory),
        });
        let check = LaunchCheck(Arc::downgrade(&launch));
        self.launch = Some(launch);
        Ok(check)
    }

    /// Called after spawn, while the supervisor still owns the receipt.
    /// Subsequent commands must go through full verification again.
    pub fn release_launch_files(&mut self) {
        self.launch = None;
    }

    /// Recheck before admission. Neither prior self-check nor a display label
    /// permits changed files, a changed build or a new Linux grant.
    pub fn verify(&self) -> io::Result<()> {
        self.verify_with(Pass::Full, Pass::Full)
    }

    fn verify_with(&self, build: Pass<'_>, candidate: Pass<'_>) -> io::Result<()> {
        self.probed.verify_check_build_with(self.policy, build)?;
        self.candidate.verify_with(candidate)?;
        #[cfg(feature = "singbox")]
        self.verify_cache_policy()?;
        #[cfg(all(windows, feature = "singbox"))]
        if let Some(name) = self.database.as_deref() {
            require_cache(cache::probe(self.working_directory(), name))?;
            self.candidate.verify_with(candidate)?;
        }
        Ok(())
    }
}

fn require_ordinary(elevated: io::Result<bool>) -> io::Result<()> {
    if elevated? {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(())
}

/// Check before any native work, including the initial build probe. Repeat
/// before staging and on every verification used for launch admission.
pub fn check_native_privileges() -> io::Result<()> {
    #[cfg(windows)]
    let elevated = crate::windows::elevated();
    #[cfg(unix)]
    let elevated = Ok(rustix::process::geteuid().is_root());
    #[cfg(not(any(unix, windows)))]
    let elevated = Err(io::ErrorKind::Unsupported.into());
    require_ordinary(elevated)
}

#[cfg(feature = "singbox")]
impl crate::VerifiedBuild {
    /// Keep the subscription's lease while a separate launch receipt pins
    /// the exact same installation and companion set through process exit.
    pub fn recheck_helper(
        &self,
        plan: &zephyr_kernel::bridge::BridgePlan,
        source: &str,
        active: &dyn Fn() -> bool,
    ) -> io::Result<CheckedConfig> {
        check_active(active)?;
        Self::reopen(&self.root, self.identity(), Some(&self.receipt()))?
            .check_helper(plan, source, active)
    }

    /// An independently probed, ordinary build runs the self-check on the
    /// exact generated document. Even the version probe must be unprivileged.
    pub fn check_helper(
        self,
        plan: &zephyr_kernel::bridge::BridgePlan,
        source: &str,
        active: &dyn Fn() -> bool,
    ) -> io::Result<CheckedConfig> {
        check_active(active)?;
        if self.identity() != &plan.build().identity || !plan.matches(source, plan.build()) {
            return Err(invalid());
        }
        let probed = self.probe_native_if(active)?;
        if plan.build() != probed.evidence.features() {
            return Err(invalid());
        }
        probed.check_candidate(CheckPolicy::Helper, active, |root| {
            Candidate::write(
                root,
                plan.build().identity.kind,
                plan.helper(),
                &BTreeMap::new(),
            )
        })
    }
}

impl ProbedBuild {
    fn verify_check_build(&self, policy: CheckPolicy) -> io::Result<()> {
        self.verify_check_build_with(policy, Pass::Full)
    }

    fn verify_check_build_with(&self, policy: CheckPolicy, pass: Pass<'_>) -> io::Result<()> {
        let current = permissions_with(&self.build.dir, &self.build.plan, pass)?;
        if self.build.identity() != &self.evidence.features.identity
            || current != self.evidence.permissions
        {
            return Err(invalid());
        }
        // Only a managed primary may carry an existing TUN grant.
        #[cfg(feature = "singbox")]
        if matches!(policy, CheckPolicy::Managed) {
            return check_native_privileges();
        }
        #[cfg(not(feature = "singbox"))]
        let _ = policy;
        current.require_native()
    }

    /// The caller must obtain explicit local approval for the inspected bytes
    /// and for each attachment. No path lookup outside the candidate directory.
    pub fn check_native(
        self,
        config: &NativeConfig<'_>,
        approved: &BTreeMap<String, &[u8]>,
        active: &dyn Fn() -> bool,
    ) -> io::Result<CheckedConfig> {
        check_active(active)?;
        if config.kind() != self.build.identity().kind {
            return Err(invalid());
        }
        let mut checked = self.check_candidate(CheckPolicy::Native, active, |root| {
            Candidate::native(root, config, approved)
        })?;
        checked.native_probes = config.local_probes().to_vec();
        Ok(checked)
    }

    /// Check only the renderer's final document with the exact ordinary build.
    /// Xray cannot inherit a managed TUN grant or a native attachment list.
    #[cfg(feature = "xray")]
    pub fn check_xray(
        self,
        config: &zephyr_kernel::xray::render::Audited,
        active: &dyn Fn() -> bool,
    ) -> io::Result<CheckedConfig> {
        check_active(active)?;
        if config.build() != self.evidence.features()
            || config.build().identity.kind != KernelKind::Xray
        {
            return Err(invalid());
        }
        self.check_candidate(CheckPolicy::Xray, active, |root| {
            Candidate::write(root, KernelKind::Xray, config.bytes(), &BTreeMap::new())
        })
    }

    /// Only accept final output from the policy audit and the same probed
    /// build, including advertised capabilities. Never write to the live home.
    #[cfg(feature = "singbox")]
    pub fn check_managed(
        self,
        config: &zephyr_kernel::managed::AuditedConfig,
        active: &dyn Fn() -> bool,
    ) -> io::Result<CheckedConfig> {
        check_active(active)?;
        if config.build() != self.evidence.features() {
            return Err(invalid());
        }
        let mut checked = self.check_candidate(CheckPolicy::Managed, active, |root| {
            let files = config
                .files()
                .iter()
                .map(|(name, bytes)| (name.clone(), bytes.as_ref()))
                .collect();
            Candidate::write(root, config.build().identity.kind, config.bytes(), &files)
        })?;
        checked.pool = config.fake_ip_pool();
        checked.database = config.fake_ip_database().map(str::to_owned);
        if let Some(pool) = checked.pool {
            let root = &checked.probed.build.root;
            let guard = CacheGuard::capture(root, pool, checked.database.as_deref())
                .map_err(|_error| io::Error::other(CacheUnavailable))?;
            checked.guard = Some(std::sync::Arc::new(guard));
        }
        #[cfg(windows)]
        if checked.database.is_some() {
            checked.verify()?;
            check_active(active)?;
        }
        Ok(checked)
    }

    fn check_candidate(
        self,
        policy: CheckPolicy,
        active: &dyn Fn() -> bool,
        stage: impl FnOnce(&Path) -> io::Result<Candidate>,
    ) -> io::Result<CheckedConfig> {
        let spec = self
            .build
            .identity()
            .kind
            .extension_probe()
            .ok_or_else(invalid)?;
        self.verify_check_build(policy)?;
        let candidate = stage(&self.build.root)?;
        check_active(active)?;
        self.verify_check_build(policy)?;
        candidate.verify()?;
        run(
            &self.build.executable().canonicalize()?,
            candidate.directory.path(),
            spec.check_args,
            PROBE_TIMEOUT,
            active,
        )?;
        check_active(active)?;
        let checked = CheckedConfig {
            probed: self,
            launch: None,
            candidate,
            policy,
            native_probes: Vec::new(),
            #[cfg(feature = "singbox")]
            guard: None,
            #[cfg(feature = "singbox")]
            pool: None,
            #[cfg(feature = "singbox")]
            database: None,
            #[cfg(feature = "singbox")]
            binding: None,
        };
        checked.verify()?;
        check_active(active)?;
        Ok(checked)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::error::Error;
    use zephyr_kernel::extension::pinned_plan;

    #[cfg(feature = "singbox")]
    #[test]
    fn cache_denial_blocks_preflight_without_exposing_the_filesystem_error() -> io::Result<()> {
        let denied = io::Error::new(io::ErrorKind::PermissionDenied, "private profile name");
        assert!(!CheckedConfig::cache_unavailable(&denied));
        let failure = require_cache(Err(denied)).err().ok_or_else(invalid)?;
        assert!(CheckedConfig::cache_unavailable(&failure));
        assert!(!failure.to_string().contains("private profile name"));
        Ok(())
    }

    #[test]
    fn native_work_requires_positive_evidence_of_ordinary_privilege() {
        for (query, expected) in [
            (Ok(false), true),
            (Ok(true), false),
            (Err(io::ErrorKind::InvalidData.into()), false),
            (Err(io::ErrorKind::PermissionDenied.into()), false),
        ] {
            let mut started = false;
            let result = require_ordinary(query).map(|()| started = true);
            assert_eq!(result.is_ok(), expected);
            assert_eq!(started, expected);
        }
    }

    #[test]
    fn capture_checks_staged_bytes_even_if_the_file_changed_before_hold() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let files = BTreeMap::from([("local.srs".to_owned(), b"first".as_slice())]);
        let candidate = Candidate::write(root.path(), KernelKind::SingBox, b"{}", &files)?;
        fs::write(candidate.directory.path().join("local.srs"), b"other")?;
        let held = candidate.hold_files()?;
        assert!(candidate.verify_with(Pass::Capture(&held)).is_err());
        Ok(())
    }

    #[test]
    fn large_attachment_read_budget_depends_on_operating_system_protection() -> io::Result<()> {
        use crate::admission::HASHED;
        let root = tempfile::tempdir()?;
        let rules = vec![42; 4 * 1024 * 1024];
        let files = BTreeMap::from([("large.srs".to_owned(), rules.as_slice())]);
        let candidate = Candidate::write(root.path(), KernelKind::SingBox, b"{}", &files)?;
        let size = rules.len() as u64 + 2;
        HASHED.set(0);
        let held = candidate.hold_files()?;
        assert_eq!(HASHED.get(), 0);
        candidate.verify_with(Pass::Capture(&held))?;
        assert_eq!(HASHED.replace(0), size);
        held.confirm()?;
        assert_eq!(HASHED.replace(0), if cfg!(windows) { 0 } else { size });
        candidate.verify_with(held.launch_pass()?)?;
        assert_eq!(HASHED.replace(0), if cfg!(windows) { 0 } else { size });
        drop(held);
        candidate.verify()?;
        assert_eq!(HASHED.replace(0), size);
        Ok(())
    }

    #[test]
    fn candidate_binds_the_exact_dependency_set_and_cleans_up() -> Result<(), Box<dyn Error>> {
        let root = tempfile::tempdir()?;
        let original = br#"{ // preserve this
            "route":{"rule_set":[{"type":"local","tag":"a","path":"local.srs"}]},
        }"#;
        let config = NativeConfig::inspect(original).map_err(|_error| "valid input")?;
        let mut approved = BTreeMap::new();
        assert!(Candidate::native(root.path(), &config, &approved).is_err());
        approved.insert("local.srs".to_owned(), b"fixture".as_slice());
        let candidate = Candidate::native(root.path(), &config, &approved)?;
        let dir = candidate.directory.path().to_owned();
        candidate.verify()?;
        assert_eq!(fs::read(dir.join(candidate.filename))?, original);
        fs::write(dir.join("local.srs"), b"changed")?;
        assert!(candidate.verify().is_err());
        fs::write(dir.join("local.srs"), b"fixture")?;
        candidate.verify()?;
        fs::write(dir.join("unexpected"), b"extra")?;
        assert!(candidate.verify().is_err());
        drop(candidate);
        assert!(!dir.exists());
        approved.insert("../other.srs".to_owned(), b"unexpected");
        assert!(Candidate::native(root.path(), &config, &approved).is_err());
        Ok(())
    }

    #[test]
    #[cfg(feature = "singbox")]
    #[ignore = "requires ZEPHYR_RELEASE_DIR with the official host archive"]
    fn official_helper_check_binds_source_and_role() -> Result<(), Box<dyn Error>> {
        use zephyr_kernel::{
            bridge::{BridgeEntry, BridgeMap, BridgePlan},
            managed::NativeTrust,
            Mihomo,
        };
        let root = tempfile::tempdir()?;
        let kind = KernelKind::SingBox;
        let plan = pinned_plan(kind)?;
        let name = plan.url.path().rsplit('/').next().ok_or("archive")?;
        let releases = std::env::var_os("ZEPHYR_RELEASE_DIR").ok_or("release dir")?;
        let archive = fs::read(Path::new(&releases).join(name))?;
        let probed = crate::StagedBuild::pinned(root.path(), kind, &archive)?.install()?;
        let source = format!("proxies: [{{name: extra, type: x-native, kernel: {}, outbound: {{type: http, server: 192.0.2.1, server_port: 8080}}}}]\nrules: ['NETWORK,UDP,REJECT','MATCH,extra']\n", kind.id());
        let make = |key: &str| {
            let entry = BridgeEntry::new(18081, "test".into(), key.repeat(32), false)?;
            let bindings = BridgeMap::new(kind, [(0, entry)])?;
            BridgePlan::compile(
                &source,
                Mihomo::default(),
                probed.evidence.features(),
                true,
                NativeTrust::ApprovedSnapshot,
                bindings,
            )
            .ok()
        };
        let delivery = make("a").ok_or("compile")?;
        let rotated = make("b").ok_or("rotate")?;
        let open = || crate::VerifiedBuild::open(root.path(), kind);
        assert!(open()?.check_helper(&delivery, "other", &|| true).is_err());
        assert!(open()?.check_helper(&delivery, &source, &|| false).is_err());
        let mut checked = probed.build.recheck_helper(&delivery, &source, &|| true)?;
        assert!(checked.is_helper() && checked.checked_helper(&delivery));
        assert!(!checked.checked_helper(&rotated));
        assert!(checked.native_probes().is_none());
        assert!(checked.primary_command().is_err());
        let first = checked.run_command()?;
        assert!(checked.run_command().is_err());
        drop(first);
        drop(checked.run_command()?);
        assert!(checked.renew_helper(&rotated, &source, &|| true).is_err());
        assert!(checked.renew_helper(&delivery, "other", &|| true).is_err());
        assert!(checked.renew_helper(&delivery, &source, &|| false).is_err());
        let mut renewed = checked.renew_helper(&delivery, &source, &|| true)?;
        assert_eq!(renewed.path(), checked.path());
        assert!(renewed.primary_command().is_err());
        drop(renewed.run_command()?);
        fs::write(checked.path(), rotated.helper())?;
        assert!(checked.renew_helper(&delivery, &source, &|| true).is_err());
        assert!(renewed.run_command().is_err());
        assert!(checked.run_command().is_err());
        Ok(())
    }

    #[test]
    #[cfg(feature = "singbox")]
    #[ignore = "requires ZEPHYR_RELEASE_DIR with the official host archive"]
    fn official_managed_check_binds_build_profile_and_final_dependency(
    ) -> Result<(), Box<dyn Error>> {
        use zephyr_kernel::{managed, Feature};
        let home = tempfile::tempdir()?;
        let kind = KernelKind::SingBox;
        let plan = pinned_plan(kind)?;
        let name = plan
            .url
            .path()
            .rsplit('/')
            .next()
            .ok_or("missing filename")?;
        let releases = std::env::var_os("ZEPHYR_RELEASE_DIR").ok_or("release dir")?;
        let archive = fs::read(Path::new(&releases).join(name))?;
        let probed = crate::StagedBuild::pinned(home.path(), kind, &archive)?.install()?;
        let source = concat!(
            include_str!("testdata/managed-rule-provider.yaml"),
            "\ndns: {enable: true, enhanced-mode: fake-ip, nameserver: ['127.0.0.1:1153']}\n",
            "profile: {store-fake-ip: false}\n",
        );
        let host = managed::Host {
            profile_id: "test",
            controller_port: 19090,
            secret: "abcdefghijklmnopqrstuvwxyz012345",
        };
        let features = probed.evidence.features().clone();
        let prepare = |build: &zephyr_kernel::BuildFeatures| {
            let pending = managed::prepare(
                source,
                build,
                managed::Providers::default(),
                managed::NativeTrust::Unconfirmed,
                &host,
                None,
                [1; 32],
            )
            .map_err(|_issue| "translation")?;
            let key = pending
                .requests()
                .keys()
                .next()
                .cloned()
                .ok_or("missing request")?;
            let body = br#"{"version":3,"rules":[{"domain":["fixture.invalid"]}]}"#;
            pending
                .bind(BTreeMap::from([(key, body.as_slice().into())]))
                .map_err(|_issue| "binding")?
                .finish(&[])
                .map_err(|_issue| "audit")
        };
        let mut other = features.clone();
        other.advertised = Some(vec![Feature::ClashApi]);
        assert_ne!(features, other);
        assert!(probed.check_managed(&prepare(&other)?, &|| true).is_err());
        let verified = crate::VerifiedBuild::open(home.path(), kind)?.probe()?;
        let config = prepare(&features)?;
        let image = verified.build.executable().canonicalize()?;
        let mut checked = verified.check_managed(&config, &|| true)?;
        assert!(checked.checked_managed(&config));
        assert!(!checked.checked_managed(&prepare(&other)?));
        let rotated = config
            .rotate_controller("1234567890abcdef1234567890abcdef")
            .map_err(|_issue| "rotate")?;
        assert!(!checked.checked_managed(&rotated));
        replay_managed(home.path(), source, &host, &checked, &config, &rotated)?;
        let pool = checked.pool.ok_or("missing transient range")?;
        assert!(checked.database.is_none());
        drop(checked.primary_command()?);
        cache::compatible(home.path(), pool, None)?;
        let (command, _lease) = checked.run_command()?;
        assert_eq!(command.get_program(), image);
        assert_eq!(command.get_current_dir(), Some(checked.working_directory()));
        assert!(command.get_args().eq(["run", "-c", "config.json"]));
        assert!(fs::read(checked.path())? == config.bytes());
        assert_eq!(config.files().len(), 1);
        let (path, body) = config.files().first_key_value().ok_or("missing file")?;
        let dependency = checked.working_directory().join(path);
        assert!(fs::read(&dependency)? == body.as_ref());
        fs::write(&dependency, b"{}")?;
        assert!(checked.run_command().is_err());
        drop(checked);
        assert!(!dependency.exists());
        // Use the public installation path, including the real version
        // slot. A bundled allocation must be visible when reopening the
        // extension as well as on the initial install path.
        crate::BundledPool::new(home.path(), home.path(), pool, false)
            .reserve()?
            .finish()?;
        let reopened = crate::VerifiedBuild::open(home.path(), kind)?.probe()?;
        let rejected = reopened
            .check_managed(&config, &|| true)
            .err()
            .ok_or("pool reused")?;
        assert!(CheckedConfig::cache_unavailable(&rejected));
        Ok(())
    }

    #[cfg(feature = "singbox")]
    fn replay_managed(
        home: &Path,
        source: &str,
        host: &zephyr_kernel::managed::Host<'_>,
        checked: &CheckedConfig,
        config: &zephyr_kernel::managed::AuditedConfig,
        rotated: &zephyr_kernel::managed::AuditedConfig,
    ) -> Result<(), Box<dyn Error>> {
        use crate::recovery::{ManagedImage, ManagedSource, Store};
        use zephyr_kernel::{
            managed,
            recovery::{Change, Journal, Run, Snapshot},
        };
        let original = b"# original before injection\r\nmixed-port: 17890\r\n";
        let material = ManagedSource {
            original,
            effective: source,
            context: b"conditional",
            providers: &BTreeMap::new(),
        };
        let key = [5; 32];
        let id = [2; 16];
        assert!(material.seal(checked, rotated, &key, id).is_err());
        let changed = ManagedSource {
            effective: &format!("# changed\n{source}"),
            ..material
        };
        assert!(changed.seal(checked, config, &key, id).is_err());
        let sealed = material.seal(checked, config, &key, id)?;
        let target = Snapshot {
            id,
            run: Run {
                session: [1; 16],
                instance: 1,
                apply: 0,
            },
        };
        let change = Change {
            operation: 1,
            target,
        };
        let mut store = Store::acquire(home)?;
        store.reserve(&Journal::default(), change, None, &[sealed])?;
        drop(store);
        let store = Store::acquire(home)?;
        assert!(ManagedImage::open(&store, &[6; 32], id).is_err());
        let saved = ManagedImage::open(&store, &key, id)?;
        drop(store);
        assert!(saved.original() == original && saved.context() == b"conditional");
        assert!(saved.effective() == source && saved.profile() == host.profile_id);
        let receipt = checked.receipt();
        let open = || crate::VerifiedBuild::reopen_files(home, checked.identity(), Some(&receipt));
        assert!(
            matches!(open()?.probe_recovery_if(b"\0\0\0\x01?", &|| true),
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied)
        );
        let probe = |active: &dyn Fn() -> bool| {
            saved.probe_receipt(home, checked.identity(), &receipt, active)
        };
        crate::admission::HASHED.set(0);
        assert!(matches!(probe(&|| false), Err(e) if e.kind() == io::ErrorKind::Interrupted));
        assert_eq!(crate::admission::HASHED.get(), 0);
        checked.probed.build.verify()?;
        let full = crate::admission::HASHED.replace(0);
        assert!(full > 0);
        let probed = probe(&|| true)?;
        assert_eq!(crate::admission::HASHED.replace(0), full);
        let restore = |scope| -> Result<_, Box<dyn Error>> {
            let plan = managed::ProviderPlan::collect(saved.effective(), saved.profile(), scope)
                .map_err(|_issue| "providers")?;
            let pending = managed::prepare(
                saved.effective(),
                probed.evidence.features(),
                saved.providers(plan)?,
                managed::NativeTrust::Unconfirmed,
                host,
                None,
                scope,
            )
            .map_err(|_issue| "translation")?;
            Ok(saved.rules(pending))
        };
        assert!(restore([2; 32])?.is_err());
        let replayed = restore([1; 32])??.finish(&[]).map_err(|_issue| "audit")?;
        let recovered = saved.recheck(probed, &replayed, &|| true)?;
        assert!(recovered.checked_managed(config));
        assert!(fs::read(recovered.path())? == config.bytes());
        for (path, bytes) in config.files() {
            assert!(fs::read(recovered.working_directory().join(path))? == bytes.as_ref());
        }
        Ok(())
    }

    #[test]
    #[ignore = "requires ZEPHYR_RELEASE_DIR with the official host archive"]
    fn official_native_attachment_keeps_bytes_and_lease() -> Result<(), Box<dyn Error>> {
        use crate::{plans::Plans, NativeSource, VerifiedBuild};

        let home = tempfile::tempdir()?;
        let kind = KernelKind::SingBox;
        let plan = pinned_plan(kind)?;
        let name = plan
            .url
            .path()
            .rsplit('/')
            .next()
            .ok_or("missing filename")?;
        let releases = std::env::var_os("ZEPHYR_RELEASE_DIR").ok_or("release dir")?;
        let archive = fs::read(Path::new(&releases).join(name))?;
        drop(crate::StagedBuild::pinned(home.path(), kind, &archive)?.install()?);
        let selected = tempfile::tempdir()?;
        let source = selected.path().join("selected.jsonc");
        let rules = selected.path().join("local.json");
        let original = br#"{ // keep this local attachment intact
            "inbounds": [{"type":"mixed", "listen":"127.0.0.1", "listen_port":22201}],
            "outbounds": [{"type":"direct"}],
            "route": {"rule_set":[{"type":"local", "tag":"local", "format":"source", "path":"local.json"}]},
        }"#;
        let dependency = br#"{"version":3,"rules":[{"domain":["fixture.invalid"]}]}"#;
        fs::write(&source, original)?;
        fs::write(&rules, dependency)?;
        let (draft, effects) = NativeSource::select(&source)
            .and_then(|doc| doc.attach(&[rules]))
            .map_err(|_error| "select")?;
        assert_eq!(effects.local_rule_sets, 1);
        let plans = Plans::default();
        let picker = plans.begin(kind, 1).map_err(|_error| "begin")?;
        plans.preview(picker, draft).map_err(|_error| "preview")?;
        selected.close()?;
        let (operation, snapshot) = plans.approve(kind, 1, 2).map_err(|_error| "approve")?;
        let verified = VerifiedBuild::open(home.path(), kind)?;
        let candidate = snapshot
            .check(verified, &|| plans.active(&operation))
            .map_err(|_error| "native self-check")?;
        plans
            .publish(operation, candidate)
            .map_err(|_error| "publish")?;
        assert!(plans.take(kind, 1).is_err());
        let mut checked = plans.take(kind, 2).map_err(|_error| "take")?;
        assert!(plans.take(kind, 2).is_err());
        let (command, _lease) = checked.run_command()?;
        assert_eq!(command.get_current_dir(), Some(checked.working_directory()));
        assert!(command.get_args().eq(["run", "-c", "config.json"]));
        assert_eq!(
            fs::read(checked.working_directory().join("local.json"))?,
            dependency
        );
        let path = checked.path();
        assert_eq!(fs::read(&path)?, original);
        assert_eq!(
            checked.rendered_sha256(),
            hex::encode(Sha256::digest(original))
        );
        assert_eq!(
            crate::uninstall(home.path(), kind)
                .err()
                .map(|error| error.kind()),
            Some(io::ErrorKind::WouldBlock)
        );
        use crate::recovery::Store;
        use zephyr_kernel::recovery::{Change, Run, Snapshot};
        let run = |instance| Run {
            session: [1; 16],
            instance,
            apply: 1,
        };
        let old = Snapshot {
            id: [1; 16],
            run: run(1),
        };
        let target = Snapshot {
            id: [2; 16],
            run: run(2),
        };
        let change = Change {
            operation: 8,
            target,
        };
        let key = [7; 32];
        let mut store = Store::acquire(home.path())?;
        let pair = [
            snapshot.seal_native(&checked, &key, old.id, b"old profile")?,
            snapshot.seal_native(&checked, &key, target.id, b"new profile")?,
        ];
        let reserved = store.reserve(&store.read()?, change, Some(old), &pair)?;
        store.update(&reserved, |j| j.apply(change, Some(old)))?;
        drop((store, snapshot, pair));
        fs::write(&path, b"{}")?;
        assert!(checked.run_command().is_err());
        drop(checked);
        assert!(!path.exists());
        assert_eq!(
            crate::uninstall(home.path(), kind)
                .err()
                .map(|error| error.kind()),
            Some(io::ErrorKind::WouldBlock)
        );
        let mut reopened = Store::acquire(home.path())?;
        let image = crate::NativeImage::open(&reopened, &key, old.id)?;
        assert!(image.context() == b"old profile");
        let (recovered, mut receipt) =
            image.recheck(VerifiedBuild::open(home.path(), kind)?, &|| true)?;
        assert!(recovered.inspect().map_err(|_issue| "reinspect")?.bytes() == original);
        assert!(fs::read(receipt.path())? == original);
        assert!(fs::read(receipt.working_directory().join("local.json"))? == dependency);
        let attachment_path = receipt.working_directory().join("local.json");
        crate::admission::HASHED.set(0);
        receipt.verify()?;
        let full = crate::admission::HASHED.replace(0);
        assert!(full > (original.len() + dependency.len()) as u64);
        let admission = receipt.verify_for_admission()?;
        let mutable = if cfg!(windows) { 0 } else { full };
        assert_eq!(crate::admission::HASHED.replace(0), full + mutable);
        admission.confirm()?;
        assert_eq!(crate::admission::HASHED.replace(0), mutable);
        drop(receipt.primary_command()?);
        let launch = crate::admission::HASHED.replace(0);
        eprintln!("admission_bytes={} launch_bytes={launch}", full + mutable);
        assert_eq!(launch, 2 * mutable);
        #[cfg(unix)]
        {
            // Identical bytes with a new identity after retirement must fail.
            fs::remove_file(&attachment_path)?;
            crate::write_new_private_file(&attachment_path, dependency)?;
            receipt.verify()?;
            assert!(receipt.primary_command().is_err());
        }
        #[cfg(windows)]
        assert!(fs::remove_file(&attachment_path).is_err());
        drop(receipt);
        assert!(admission.confirm().is_err());
        assert!(!attachment_path.exists());
        let stopped = reopened.update(&reopened.read()?, zephyr_kernel::recovery::Journal::stop)?;
        reopened.update(&stopped, zephyr_kernel::recovery::Journal::start_after_stop)?;
        drop(reopened);
        crate::uninstall(home.path(), kind)?.cleanup()?;
        Ok(())
    }
}
