//! Check both rollback documents without network or access to live home state.
//! Never retry outside the platform sandbox.
#[cfg(target_os = "linux")]
use super::anonymous::Startup;
#[cfg(not(target_os = "linux"))]
use super::portable::Startup;
use super::{missing::Leaf, BundledLaunch, BundledReplay, BundledRunFile, BundledSource};
use crate::{
    invalid,
    probe::{Workspace, MAX_DEPENDENCIES, MAX_TOTAL},
    read_provider_file,
    recovery::codec::DOCUMENT,
    write_new_private_file, ProviderFile,
};
use sha2::Digest as _;
use std::{
    collections::BTreeMap,
    fs, io,
    path::Path,
    process::{Command, Stdio},
    sync::Arc,
};
use zephyr_kernel::{mihomo::RollbackPorts, Kernel, LaunchMode};

type Diagnostic<'a> = Option<&'a zephyr_kernel::mihomo::SpeedTest<'a>>;

enum Host<'a> {
    Ordinary(Diagnostic<'a>),
    #[cfg(feature = "singbox")]
    Hosted(&'a zephyr_kernel::managed::TunPlan, Diagnostic<'a>),
}

#[cfg(all(target_os = "linux", feature = "singbox"))]
mod comparison;
#[cfg(all(target_os = "linux", feature = "singbox"))]
pub use comparison::ProbeLaunch;

/// Non-serializable. Only this delivery and the files checked with it may
/// take part in the handoff. Staging disappears before returning the receipt.
pub struct BundledCheck {
    launch: Arc<BundledLaunch>,
    ports: RollbackPorts,
    delivered: Arc<[u8]>,
    report: zephyr_kernel::RenderReport,
    files: BTreeMap<String, Leaf>,
    copies: BTreeMap<String, Vec<u8>>,
}

#[cfg(any(target_os = "macos", all(test, target_os = "linux")))]
mod darwin;
#[cfg(target_os = "macos")]
use darwin::isolated;

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn isolated(
    _launch: &BundledLaunch,
    _work: &Path,
    _bytes: &[u8],
    _active: &dyn Fn() -> bool,
) -> io::Result<()> {
    // A private staging directory alone cannot deny network access.
    Err(io::ErrorKind::Unsupported.into())
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
fn check_args(launch: &BundledLaunch, config: &str) -> io::Result<Vec<std::ffi::OsString>> {
    let mut spec = Kernel::default()
        .launch(launch.paths(), LaunchMode::Check, &[])
        .map_err(|_args| invalid())?;
    let last = spec.args.last_mut().ok_or_else(invalid)?;
    if last != super::name(&launch.paths().rendered)? {
        return Err(invalid());
    }
    *last = config.into();
    Ok(spec.args)
}

#[cfg(target_os = "linux")]
fn isolated(
    launch: &BundledLaunch,
    work: &Path,
    bytes: &[u8],
    active: &dyn Fn() -> bool,
) -> io::Result<()> {
    use std::os::unix::fs::MetadataExt as _;
    const CONFIG: &str = "/check.yaml";
    let wrapper = Path::new("/usr/bin/bwrap");
    let meta = wrapper.symlink_metadata()?;
    if !meta.is_file() || meta.uid() != 0 || meta.mode() & 0o6022 != 0 {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    let config = Startup::new(bytes)?.reader()?;
    // Bind the checked handle via the inherited descriptor. Keep all
    // profile text, dependency names and credentials off the command line.
    let mut child = Command::new(wrapper);
    child
        .env_clear()
        .current_dir(work)
        .stdin(launch.installed.executable.try_clone()?)
        .args([
            "--unshare-all",
            "--die-with-parent",
            "--new-session",
            "--cap-drop",
            "ALL",
            "--ro-bind",
            "/proc/self/fd/0",
            "/kernel",
            "--ro-bind",
        ])
        .arg(work)
        // Bubblewrap closes fd 2 after copying it into the namespace.
        // Go needs /dev/null to reopen that fd before entering main.
        .args([
            "/work",
            "--dev-bind",
            "/dev/null",
            "/dev/null",
            "--ro-bind-data",
            "2",
            CONFIG,
            "--chdir",
            "/work",
            "--",
            "/kernel",
        ])
        .args(check_args(launch, CONFIG)?);
    launch.confirm()?;
    crate::probe::isolated_check(&mut child, config, active)
}

impl BundledLaunch {
    /// Establish the initial content manifest from the actual delivered
    /// document. Use the same aggregate limits as the isolated staging pass.
    pub fn manifest(
        &self,
        delivered: &[u8],
        active: &dyn Fn() -> bool,
    ) -> io::Result<BTreeMap<String, [u8; 32]>> {
        self.confirm()?;
        let required = zephyr_kernel::mihomo::rollback_files(delivered)
            .filter(|files| files.len() <= MAX_DEPENDENCIES)
            .ok_or_else(invalid)?;
        let mut budget = MAX_TOTAL;
        let mut manifest = BTreeMap::new();
        for name in required {
            let bytes = read_provider_file(&self.paths().home, &name, budget, active)?;
            budget = budget.checked_sub(bytes.len() as u64).ok_or_else(invalid)?;
            manifest.insert(name, sha2::Sha256::digest(&bytes).into());
        }
        self.confirm()?;
        Ok(manifest)
    }
}

struct Staging {
    live: BTreeMap<String, Leaf>,
    staged: Vec<ProviderFile>,
    copies: BTreeMap<String, Vec<u8>>,
}

fn stage(
    launch: &BundledLaunch,
    work: &Path,
    dependencies: &BTreeMap<String, [u8; 32]>,
    archived: Option<&BTreeMap<String, &[u8]>>,
    active: &dyn Fn() -> bool,
) -> io::Result<Staging> {
    let mut copies = BTreeMap::new();
    let mut live = BTreeMap::new();
    let mut staged = Vec::new();
    let mut budget = MAX_TOTAL;
    for (relative, digest) in dependencies {
        // read_provider_file checks every component before we may use it
        // below the private staging directory, including nested paths.
        let home = &launch.paths().home;
        let (bytes, held) = match read_provider_file(home, relative, budget, active) {
            Ok(bytes) => (
                bytes,
                Some(ProviderFile::verify(home, relative, *digest, active)?),
            ),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let copy = archived
                    .and_then(|files| files.get(relative))
                    .ok_or(error)?;
                (copy.to_vec(), None)
            }
            Err(error) => return Err(error),
        };
        budget = budget.checked_sub(bytes.len() as u64).ok_or_else(invalid)?;
        live.insert(relative.clone(), Leaf::pin(home, relative, *digest, held)?);
        let path = work.join(relative);
        fs::create_dir_all(path.parent().ok_or_else(invalid)?)?;
        write_new_private_file(&path, &bytes)?;
        staged.push(ProviderFile::verify(work, relative, *digest, active)?);
        copies.insert(relative.clone(), bytes);
    }
    Ok(Staging {
        live,
        staged,
        copies,
    })
}

impl BundledCheck {
    /// The host supplies the exact scoped dependency manifest from the
    /// authenticated context. Missing, changed and unapproved paths fail
    /// closed. Custom switches that could skip the check are not accepted.
    pub fn prepare(
        root: &Path,
        launch: Arc<BundledLaunch>,
        source: &BundledSource<'_>,
        dependencies: &BTreeMap<String, [u8; 32]>,
        speed: Option<&zephyr_kernel::mihomo::SpeedTest<'_>>,
        active: &dyn Fn() -> bool,
    ) -> io::Result<Self> {
        Self::check(
            root,
            launch,
            source,
            dependencies,
            Host::Ordinary(speed),
            None,
            active,
        )
    }

    /// Only for a checked hosted primary or its exact fallback. No external
    /// files can accompany either document into the privileged host.
    #[cfg(feature = "singbox")]
    pub fn prepare_hosted(
        root: &Path,
        launch: Arc<BundledLaunch>,
        source: &BundledSource<'_>,
        device: &zephyr_kernel::managed::TunPlan,
        speed: Diagnostic<'_>,
        active: &dyn Fn() -> bool,
    ) -> io::Result<Self> {
        Self::check(
            root,
            launch,
            source,
            &BTreeMap::new(),
            Host::Hosted(device, speed),
            None,
            active,
        )
    }

    #[cfg(feature = "singbox")]
    pub fn replay_hosted(
        root: &Path,
        launch: Arc<BundledLaunch>,
        replay: &BundledReplay<'_>,
        device: &zephyr_kernel::managed::TunPlan,
        speed: Diagnostic<'_>,
        active: &dyn Fn() -> bool,
    ) -> io::Result<Self> {
        if !replay.copies.is_empty() {
            return Err(invalid());
        }
        Self::prepare_hosted(root, launch, &replay.source, device, speed, active)
    }

    /// Only the authenticated recovery path may supply absent local files.
    /// Existing files always have to match. No writes reach the live home
    /// until the recovery owner installs the checked delivery.
    pub fn replay(
        root: &Path,
        launch: Arc<BundledLaunch>,
        replay: &BundledReplay<'_>,
        dependencies: &BTreeMap<String, [u8; 32]>,
        speed: Option<&zephyr_kernel::mihomo::SpeedTest<'_>>,
        active: &dyn Fn() -> bool,
    ) -> io::Result<Self> {
        let checked = Self::check(
            root,
            launch,
            &replay.source,
            dependencies,
            Host::Ordinary(speed),
            Some(&replay.copies),
            active,
        )?;
        checked.confirm_copies(&replay.copies)?;
        Ok(checked)
    }

    fn check(
        root: &Path,
        launch: Arc<BundledLaunch>,
        source: &BundledSource<'_>,
        dependencies: &BTreeMap<String, [u8; 32]>,
        host: Host<'_>,
        archived: Option<&BTreeMap<String, &[u8]>>,
        active: &dyn Fn() -> bool,
    ) -> io::Result<Self> {
        if !active() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let standard = Kernel::default()
            .launch(launch.paths(), LaunchMode::Run, &[])
            .map_err(|_args| invalid())?;
        if standard != *launch.run()
            || dependencies.len() > MAX_DEPENDENCIES
            || !(1..=DOCUMENT).contains(&source.delivered.len())
            || root.canonicalize()? == launch.paths().home.canonicalize()?
        {
            return Err(invalid());
        }
        let report = source.verify_projection()?;
        let ports = match host {
            Host::Ordinary(speed) => RollbackPorts::for_host(source.delivered, speed),
            #[cfg(feature = "singbox")]
            Host::Hosted(expected, speed) => zephyr_kernel::managed::TunPlan::from_bundled(
                source.delivered,
                launch.identity().platform,
                speed,
            )
            .and_then(|(plan, ports)| (&plan == expected).then_some(ports)),
        }
        .filter(|plan| plan.closed().len() <= DOCUMENT)
        .ok_or(io::ErrorKind::Unsupported)?;
        let required =
            zephyr_kernel::mihomo::rollback_files(source.delivered).ok_or_else(invalid)?;
        if !required.iter().eq(dependencies.keys())
            || zephyr_kernel::mihomo::rollback_files(ports.closed()).as_ref() != Some(&required)
        {
            return Err(invalid());
        }
        launch.confirm()?;
        let directory = Workspace::with_prefix(root, ".rollback-")?;
        let work = directory.path();
        let Staging {
            live: files,
            staged,
            copies,
        } = stage(&launch, work, dependencies, archived, active)?;
        if !zephyr_kernel::mihomo::rollback_rule_files_valid(source.delivered, &copies) {
            return Err(invalid());
        }
        #[cfg(windows)]
        let sandbox = crate::windows::sandbox::Check::new(
            work,
            &launch.installed.executable,
            &launch.identity().executable_sha256,
            dependencies.keys(),
            active,
        )?;
        #[cfg(windows)]
        let isolated =
            |launch: &BundledLaunch, _: &Path, bytes: &[u8], active: &dyn Fn() -> bool| {
                let config = Startup::new(bytes)?.reader()?;
                let args = check_args(launch, Startup::PATH)?;
                launch.confirm()?;
                sandbox.run(&args, &config, active)?;
                launch.confirm()
            };
        // Check both the preserved delivery and the controller-only startup
        // against the same immutable attachments before retiring any child.
        for bytes in [source.delivered, ports.closed()] {
            isolated(&launch, work, bytes, active)?;
            ProviderFile::confirm_batch(&staged, work)?;
        }
        #[cfg(windows)]
        sandbox.close()?;
        drop(staged);
        directory.close()?;
        let receipt = Self {
            launch,
            ports,
            files,
            copies,
            delivered: source.delivered.into(),
            report,
        };
        receipt.confirm()?;
        Ok(receipt)
    }

    /// Seal the exact copies used in the isolated check. Never reopen a
    /// mutable source path to obtain the bytes for the rollback image.
    pub fn seal(
        &self,
        source: &BundledSource<'_>,
        key: &[u8; 32],
        id: [u8; 16],
    ) -> io::Result<crate::recovery::SealedSnapshot> {
        self.confirm()?;
        if source.delivered != self.delivered() {
            return Err(invalid());
        }
        source.seal(&self.launch, key, id, &self.copies)
    }

    pub fn confirm_copies(&self, copies: &BTreeMap<String, &[u8]>) -> io::Result<()> {
        if copies.len() != self.copies.len()
            || self
                .copies
                .iter()
                .any(|(name, content)| copies.get(name).copied() != Some(content.as_slice()))
        {
            return Err(invalid());
        }
        self.confirm()
    }

    /// Short admission check. The caller separately revalidates profile,
    /// host policy, choices and ownership of the retiring run.
    pub fn confirm(&self) -> io::Result<()> {
        self.launch.confirm()?;
        let home = &self.launch.paths().home;
        for (name, pin) in &self.files {
            pin.confirm(home, name)?;
        }
        Ok(())
    }

    #[must_use]
    pub fn launch(&self) -> &BundledLaunch {
        &self.launch
    }

    #[must_use]
    pub fn delivered(&self) -> &[u8] {
        &self.delivered
    }
}

/// The ordinary run file may contain an unapplied draft. A handoff may reuse
/// an exact private copy or recreate a missing one, never displace a draft.
pub struct BundledDelivery {
    check: BundledCheck,
    file: BundledRunFile,
    local: Option<Arc<Startup>>,
}

impl BundledCheck {
    /// Before retirement, bind the current file version or prove absence.
    /// A different draft blocks the operation while the old process is live.
    pub fn bind(self, active: &dyn Fn() -> bool) -> io::Result<BundledDelivery> {
        self.confirm()?;
        let file = BundledRunFile::bind(Arc::clone(&self.launch), &self.delivered, active)?;
        self.delivery(file)
    }

    /// A change of TUN host can keep the same kernel. Leave the predecessor
    /// available for rollback until the trial passes its observation window.
    pub fn bind_switch(self, previous: &BundledDelivery) -> io::Result<BundledDelivery> {
        self.confirm()?;
        previous.confirm()?;
        if self.ports.requires_host() == previous.check.ports.requires_host() {
            return Err(invalid());
        }
        let file = previous
            .file
            .replacement(Arc::clone(&self.launch), &self.delivered)?;
        self.delivery(file)
    }

    fn delivery(self, file: BundledRunFile) -> io::Result<BundledDelivery> {
        let local = if self.ports.requires_host() {
            None
        } else {
            Some(Arc::new(Startup::new(self.ports.closed())?))
        };
        let delivery = BundledDelivery {
            check: self,
            file,
            local,
        };
        delivery.confirm()?;
        Ok(delivery)
    }
}

impl BundledDelivery {
    /// For checking directory occupancy before publishing missing files.
    /// Only `installed` authorizes building the startup command.
    #[must_use]
    pub fn paths(&self) -> &zephyr_kernel::KernelPaths {
        self.check.launch.paths()
    }

    #[must_use]
    pub const fn run_file(&self) -> &BundledRunFile {
        &self.file
    }

    /// Bind the service request to both isolated checks before retirement.
    /// The service receives only the original and rebuilds the closed copy.
    #[cfg(feature = "singbox")]
    pub fn hosted_input(&self) -> io::Result<(&BundledCheck, &[u8])> {
        if !self.check.ports.requires_host() || self.local.is_some() {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        self.confirm()?;
        Ok((&self.check, self.check.ports.closed()))
    }

    /// The caller keeps the private startup file alive through the first
    /// authenticated readback. The accepted run file remains unchanged.
    pub fn controller_only(&self, active: &dyn Fn() -> bool) -> io::Result<ControllerOnly> {
        let launch = self.installed()?;
        if !active() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let startup = Arc::clone(self.local.as_ref().ok_or(io::ErrorKind::PermissionDenied)?);
        let mut command = launch.run().clone();
        let last = command.args.last_mut().ok_or_else(invalid)?;
        if *last != super::name(&launch.paths().rendered)? {
            return Err(invalid());
        }
        *last = Startup::PATH.into();
        let plan = ControllerOnly {
            startup,
            command,
            file: self.file.clone(),
        };
        plan.confirm()?;
        self.check.confirm()?;
        Ok(plan)
    }

    #[must_use]
    pub const fn initial_mode(&self) -> zephyr_kernel::control::Mode {
        self.check.ports.initial_mode()
    }

    #[must_use]
    pub fn open_ports(&self) -> zephyr_kernel::ClashRequest {
        self.check.ports.open()
    }

    #[must_use]
    pub const fn report(&self) -> &zephyr_kernel::RenderReport {
        &self.check.report
    }

    pub fn confirm(&self) -> io::Result<()> {
        self.check.confirm()?;
        if let Some(local) = &self.local {
            local.confirm()?;
        }
        self.file.confirm()
    }

    /// Recheck the original parents and retain strict admission semantics
    /// until the caller has established exclusive rollback ownership.
    pub fn after_retirement(&mut self) -> io::Result<()> {
        self.check.launch.confirm()?;
        let home = &self.check.launch.paths().home;
        for (name, pin) in &mut self.check.files {
            pin.after_retirement(home, name)?;
        }
        self.confirm()
    }

    /// Only after the recovery owner has proved retirement. A concurrent
    /// creator wins, even if it creates a file with the intended contents.
    pub fn install(&mut self, active: &dyn Fn() -> bool) -> io::Result<()> {
        self.install_inner(active, false)
    }

    /// A new target is not an ordinary fallback. Keep its original bytes in
    /// a private transaction file even after the controller opens listeners.
    pub fn require_trial_slot(&self) -> io::Result<()> {
        if !self.file.staged()? {
            return Err(invalid());
        }
        self.confirm()
    }

    pub fn install_trial(&mut self, active: &dyn Fn() -> bool) -> io::Result<()> {
        self.require_trial_slot()?;
        self.install_inner(active, true)
    }

    fn install_inner(&mut self, active: &dyn Fn() -> bool, trial: bool) -> io::Result<()> {
        self.confirm()?;
        if !active() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        for (name, pin) in &mut self.check.files {
            if !pin.installed() {
                let copy = self.check.copies.get(name).ok_or_else(invalid)?;
                pin.install(&self.check.launch.paths().home, name, copy, active)?;
            }
        }
        self.confirm()?;
        self.file.install(&self.check.delivered, active, trial)?;
        self.confirm()
    }

    /// An absent path can pass preflight but cannot authorize a launch.
    pub fn installed(&self) -> io::Result<&Arc<BundledLaunch>> {
        if self.check.files.values().any(|pin| !pin.installed()) {
            return Err(invalid());
        }
        if !self.file.installed()? {
            return Err(invalid());
        }
        self.confirm()?;
        Ok(&self.check.launch)
    }
}

pub struct ControllerOnly {
    startup: Arc<Startup>,
    command: zephyr_kernel::LaunchSpec,
    file: BundledRunFile,
}

impl ControllerOnly {
    pub fn confirm(&self) -> io::Result<()> {
        self.file.confirm()?;
        self.startup.confirm()
    }

    /// Both streams are read-only. Linux reads the sealed file via fd 2;
    /// other hosts use mihomo's stdin mode and hold the lease on fd 2.
    pub fn attach(&self, command: &mut Command, lease: Stdio) -> io::Result<()> {
        self.confirm()?;
        command.stdout(Stdio::null());
        #[cfg(target_os = "linux")]
        command.stdin(lease).stderr(self.startup_stderr()?);
        #[cfg(not(target_os = "linux"))]
        self.startup.attach(command, lease)?;
        Ok(())
    }

    #[cfg(target_os = "linux")]
    pub fn startup_stderr(&self) -> io::Result<fs::File> {
        self.file.confirm()?;
        self.startup.reader()
    }

    #[must_use]
    pub const fn command(&self) -> &zephyr_kernel::LaunchSpec {
        &self.command
    }
}
