//! Run only verified, locally pinned programs, with a private working directory.
#[cfg(all(target_os = "linux", feature = "singbox"))]
pub use check::signal::{SignalWrite, StagedSignal};
mod check;
#[cfg(feature = "singbox")]
pub(crate) use check::CacheGuard;
pub use check::{check_native_privileges, CheckedConfig, LaunchCheck, RuntimeLease};
#[cfg(feature = "singbox")]
pub use check::{BundledPool, BundledWriter};
pub(crate) use check::{Workspace, MAX_DEPENDENCIES, MAX_TOTAL};

use crate::{invalid, OpenedBuild, StagedBuild, VerifiedBuild};
use std::{
    fs,
    io::{self, Read as _},
    path::Path,
    process::{Child, ChildStdout, Command, Output, Stdio},
    thread,
    time::{Duration, Instant},
};
use zephyr_kernel::{BuildFeatures, BuildIdentity};

pub(crate) const PROBE_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_OUTPUT: usize = 16 * 1024;

/// The minimal check does not authorize starting a profile.
pub struct ProbedBuild {
    pub build: VerifiedBuild,
    pub evidence: ProbeEvidence,
}

/// Process-local only. A display label or a serialized capability list cannot
/// manufacture this receipt. The process fixes the architecture and adapter.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProbeEvidence {
    features: BuildFeatures,
    permissions: Permissions,
}

impl ProbeEvidence {
    /// An equality check against a fresh probe, never an execution receipt.
    #[cfg(feature = "singbox")]
    pub(crate) fn recovery_evidence(&self) -> io::Result<Vec<u8>> {
        let mut bytes = Vec::new();
        crate::recovery::codec::put(&mut bytes, &self.permissions.grant()?)?;
        serde_json::to_writer(&mut bytes, self.features()).map_err(|_encoding| invalid())?;
        Ok(bytes)
    }

    #[must_use]
    pub const fn features(&self) -> &BuildFeatures {
        &self.features
    }
}

#[cfg(all(target_os = "linux", feature = "singbox"))]
impl ProbedBuild {
    pub(crate) fn verify_ordinary(&self) -> io::Result<()> {
        let current = permissions(&self.build.dir, &self.build.plan)?;
        current.require_native()?;
        if current != self.evidence.permissions
            || self.build.identity() != &self.evidence.features.identity
        {
            return Err(invalid());
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Permissions {
    #[cfg(target_os = "linux")]
    capabilities: crate::linux::FileCapabilities,
}

impl Permissions {
    #[cfg(feature = "singbox")]
    fn grant(self) -> io::Result<Vec<u8>> {
        #[cfg(target_os = "linux")]
        let grant = match self.capabilities {
            crate::linux::FileCapabilities::Absent => "absent",
            crate::linux::FileCapabilities::Unsupported => "unsupported",
            crate::linux::FileCapabilities::Tun => "tun",
        };
        #[cfg(not(target_os = "linux"))]
        let grant = "ordinary";
        serde_json::to_vec(&(std::env::consts::OS, grant)).map_err(|_encoding| invalid())
    }

    fn require_native(self) -> io::Result<()> {
        check_native_privileges()?;
        #[cfg(target_os = "linux")]
        if self.capabilities == crate::linux::FileCapabilities::Tun {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        Ok(())
    }
}

fn permissions(dir: &Path, plan: &zephyr_kernel::dist::InstallPlan) -> io::Result<Permissions> {
    permissions_with(dir, plan, crate::admission::Pass::Full)
}

fn permissions_with(
    dir: &Path,
    plan: &zephyr_kernel::dist::InstallPlan,
    pass: crate::admission::Pass<'_>,
) -> io::Result<Permissions> {
    inspect_permissions(crate::verify_files_with(dir, plan, pass)?)
}

#[cfg_attr(
    not(target_os = "linux"),
    expect(
        clippy::unnecessary_wraps,
        reason = "only Linux reads file capabilities"
    )
)]
fn inspect_permissions(file: fs::File) -> io::Result<Permissions> {
    #[cfg(target_os = "linux")]
    let capabilities = crate::linux::inspect(&file)?;
    drop(file);
    Ok(Permissions {
        #[cfg(target_os = "linux")]
        capabilities,
    })
}

impl StagedBuild {
    /// Verify again before execution and after both isolated checks.
    pub fn install(self) -> io::Result<ProbedBuild> {
        self.install_if(&|| true, || true)
    }

    /// Only the current worker may commit, even if a blocking probe finished
    /// after every subscriber cancelled and another transfer has started.
    pub fn install_if(
        self,
        active: &dyn Fn() -> bool,
        admit: impl FnOnce() -> bool,
    ) -> io::Result<ProbedBuild> {
        check_active(active)?;
        let permissions = permissions(self.dir.path(), &self.plan)?;
        let features = probe(&self.executable(), self.identity(), &self.home, active)?;
        if !admit() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let guard = crate::lease::acquire(&self.home, &self.plan)?;
        let plan = self.plan.clone();
        let identity = self.identity.clone();
        let root = self.root.clone();
        let dir = self.publish()?;
        Ok(ProbedBuild {
            build: VerifiedBuild {
                root,
                _lease: guard,
                dir,
                plan,
                identity,
            },
            evidence: ProbeEvidence {
                features,
                permissions,
            },
        })
    }
}

impl VerifiedBuild {
    pub fn probe(self) -> io::Result<ProbedBuild> {
        self.probe_if(&|| true)
    }

    pub fn probe_if(self, active: &dyn Fn() -> bool) -> io::Result<ProbedBuild> {
        self.probe_reusing(active, None)
    }

    pub fn probe_reusing(
        self,
        active: &dyn Fn() -> bool,
        prior: Option<ProbeEvidence>,
    ) -> io::Result<ProbedBuild> {
        self.probe_using(active, prior, |build, _permissions| build.run_probe(active))
    }

    pub fn probe_native_if(self, active: &dyn Fn() -> bool) -> io::Result<ProbedBuild> {
        // Even the version and minimal-config children must run without
        // privileges when a user requests a native preflight.
        self.probe_using(active, None, |build, permissions| {
            permissions.require_native()?;
            build.run_probe(active)
        })
    }

    fn run_probe(&self, active: &dyn Fn() -> bool) -> io::Result<BuildFeatures> {
        let home = self
            .dir
            .parent()
            .and_then(Path::parent)
            .ok_or_else(invalid)?;
        probe(&self.executable(), self.identity(), home, active)
    }

    fn probe_using(
        self,
        active: &dyn Fn() -> bool,
        prior: Option<ProbeEvidence>,
        run_probe: impl FnOnce(&Self, Permissions) -> io::Result<BuildFeatures>,
    ) -> io::Result<ProbedBuild> {
        check_active(active)?;
        self.open_verified()?.probe_using(active, prior, run_probe)
    }

    pub(super) fn open_verified(self) -> io::Result<OpenedBuild> {
        let executable = crate::verify_files(&self.dir, &self.plan)?;
        Ok(OpenedBuild {
            build: self,
            executable,
        })
    }
}

impl OpenedBuild {
    #[cfg(feature = "singbox")]
    pub(super) fn probe_recovery_if(
        self,
        mut expected: &[u8],
        active: &dyn Fn() -> bool,
    ) -> io::Result<ProbedBuild> {
        let grant = crate::recovery::codec::take(&mut expected, 128)?;
        self.probe_using(active, None, |build, permissions| {
            check_native_privileges()?;
            if grant != permissions.grant()? {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            build.run_probe(active)
        })
    }

    fn probe_using(
        self,
        active: &dyn Fn() -> bool,
        prior: Option<ProbeEvidence>,
        run_probe: impl FnOnce(&VerifiedBuild, Permissions) -> io::Result<BuildFeatures>,
    ) -> io::Result<ProbedBuild> {
        let permissions = inspect_permissions(self.executable)?;
        check_active(active)?;
        let evidence = if let Some(cached) = prior.filter(|proof| {
            proof.features.identity == self.build.identity && proof.permissions == permissions
        }) {
            cached
        } else {
            ProbeEvidence {
                features: run_probe(&self.build, permissions)?,
                permissions,
            }
        };
        Ok(ProbedBuild {
            build: self.build,
            evidence,
        })
    }
}

pub(crate) fn check_active(active: &dyn Fn() -> bool) -> io::Result<()> {
    if active() {
        Ok(())
    } else {
        Err(io::ErrorKind::Interrupted.into())
    }
}

fn probe(
    executable: &Path,
    identity: &BuildIdentity,
    home: &Path,
    active: &dyn Fn() -> bool,
) -> io::Result<BuildFeatures> {
    check_active(active)?;
    let spec = identity.kind.extension_probe().ok_or_else(invalid)?;
    let absolute = executable.canonicalize()?;
    let work = crate::private_workspace(home, ".probe-")?;
    let output = run(
        &absolute,
        work.path(),
        spec.version_args,
        PROBE_TIMEOUT,
        active,
    )?;
    check_active(active)?;
    let version = std::str::from_utf8(&output.stdout).map_err(|_encoding| invalid())?;
    let features = (spec.parse)(version, identity, std::env::consts::ARCH).ok_or_else(invalid)?;
    fs::write(work.path().join(spec.filename), spec.minimal)?;
    run(
        &absolute,
        work.path(),
        spec.check_args,
        PROBE_TIMEOUT,
        active,
    )?;
    check_active(active)?;
    Ok(features)
}

// Keep startup and self-check in the same environment. Never inherit a
// desktop proxy, controller secret or configuration search path.
fn isolated_command(executable: &Path, cwd: &Path, args: &[&str]) -> Command {
    let mut command = Command::new(executable);
    command.current_dir(cwd).args(args).env_clear();
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        if let Some(system) = std::env::var_os("SystemRoot") {
            command.env("SystemRoot", system);
        }
    }
    command
}

fn run(
    executable: &Path,
    cwd: &Path,
    args: &[&str],
    timeout: Duration,
    active: &dyn Fn() -> bool,
) -> io::Result<Output> {
    let mut command = isolated_command(executable, cwd, args);
    let output = bounded_output(&mut command, timeout, active)?;
    if !output.status.success() {
        return Err(invalid());
    }
    Ok(output)
}

/// Read only bounded stdout. Ignore stderr, which can include secrets. The
/// deadline covers both a child waiting silently and one flooding its pipe.
pub fn version_output(command: &mut Command) -> io::Result<Output> {
    bounded_output(command, Duration::from_secs(3), &|| true)
}

/// The isolated primary check passes the verified executable as fd 0 and
/// a read-only sealed configuration as fd 2. The wrapper consumes fd 2.
/// Only the exit status may escape, never configuration diagnostics.
#[cfg(target_os = "linux")]
pub(crate) fn isolated_check(
    command: &mut Command,
    config: std::fs::File,
    active: &dyn Fn() -> bool,
) -> io::Result<()> {
    command.stderr(config);
    check_status(command, active)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn check_status(command: &mut Command, active: &dyn Fn() -> bool) -> io::Result<()> {
    if !collect_output(command, PROBE_TIMEOUT, active)?
        .status
        .success()
    {
        return Err(invalid());
    }
    check_active(active)
}

fn bounded_output(
    command: &mut Command,
    timeout: Duration,
    active: &dyn Fn() -> bool,
) -> io::Result<Output> {
    command.stdin(Stdio::null()).stderr(Stdio::null());
    collect_output(command, timeout, active)
}

#[cfg(all(test, target_os = "macos"))]
pub(crate) fn sandbox_fixture_output(command: &mut Command) -> io::Result<Output> {
    collect_output(command, PROBE_TIMEOUT, &|| true)
}

fn collect_output(
    command: &mut Command,
    timeout: Duration,
    active: &dyn Fn() -> bool,
) -> io::Result<Output> {
    command.stdout(Stdio::piped());
    check_active(active)?;
    let mut child = command.spawn()?;
    let result = collect(&mut child, timeout, active);
    if result.is_err() {
        let _ = child.kill();
        let _ = child.wait();
    }
    result
}

#[cfg(unix)]
fn read_ready(pipe: &mut ChildStdout, buffer: &mut [u8]) -> io::Result<usize> {
    pipe.read(buffer)
}

#[cfg(windows)]
#[allow(unsafe_code)]
fn read_ready(pipe: &mut ChildStdout, buffer: &mut [u8]) -> io::Result<usize> {
    use std::{os::windows::io::AsRawHandle as _, ptr::null_mut};
    use windows_sys::Win32::System::Pipes::PeekNamedPipe;

    let mut available = 0;
    // SAFETY: pipe owns a live anonymous pipe handle for this call. The only
    // output is a valid DWORD, and no bytes are copied into a caller buffer.
    let ok = unsafe {
        PeekNamedPipe(
            pipe.as_raw_handle(),
            null_mut(),
            0,
            null_mut(),
            &mut available,
            null_mut(),
        )
    };
    if ok == 0 {
        let error = io::Error::last_os_error();
        return if error.kind() == io::ErrorKind::BrokenPipe {
            Ok(0)
        } else {
            Err(error)
        };
    }
    if available == 0 {
        return Err(io::ErrorKind::WouldBlock.into());
    }
    // Only this thread owns the read end. No other reader can drain the
    // reported bytes between PeekNamedPipe and ReadFile.
    let count = buffer.len().min(available as usize);
    pipe.read(buffer.get_mut(..count).ok_or_else(invalid)?)
}

fn collect(child: &mut Child, timeout: Duration, active: &dyn Fn() -> bool) -> io::Result<Output> {
    let started = Instant::now();
    let mut pipe = child.stdout.take().ok_or_else(invalid)?;
    #[cfg(unix)]
    {
        use rustix::fs::{fcntl_getfl, fcntl_setfl, OFlags};
        fcntl_setfl(&pipe, fcntl_getfl(&pipe)? | OFlags::NONBLOCK)?;
    }
    let mut stdout = Vec::new();
    let mut buffer = [0; 4096];
    loop {
        check_active(active)?;
        let remaining = timeout.saturating_sub(started.elapsed());
        if remaining.is_zero() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        match read_ready(&mut pipe, &mut buffer) {
            Ok(0) => {
                if let Some(status) = child.try_wait()? {
                    return Ok(Output {
                        status,
                        stdout,
                        stderr: Vec::new(),
                    });
                }
            }
            Ok(n) if n > MAX_OUTPUT - stdout.len() => return Err(invalid()),
            Ok(n) => {
                stdout.extend_from_slice(buffer.get(..n).ok_or_else(invalid)?);
                continue;
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
            Err(error) => return Err(error),
        }
        thread::sleep(remaining.min(Duration::from_millis(10)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::error::Error;
    use zephyr_kernel::{extension::pinned_plan, KernelKind};

    #[cfg(target_os = "linux")]
    #[test]
    fn native_version_probe_cannot_inherit_a_tun_grant() {
        let elevated = Permissions {
            capabilities: crate::linux::FileCapabilities::Tun,
        };
        let mut children = 0;
        let result = elevated.require_native().map(|()| children += 1);
        assert_eq!(
            result.err().map(|err| err.kind()),
            Some(io::ErrorKind::PermissionDenied)
        );
        assert_eq!(children, 0);
    }

    #[test]
    fn unchanged_build_reuses_only_matching_process_evidence() -> Result<(), Box<dyn Error>> {
        let root = tempfile::tempdir()?;
        let calls = std::cell::Cell::new(0);
        let run = |build: &VerifiedBuild, _permissions: Permissions| {
            calls.set(calls.get() + 1);
            Ok(BuildFeatures {
                identity: build.identity().clone(),
                advertised: None,
            })
        };
        let (plan, bytes) = crate::tests::fixture(b"first", false)?;
        StagedBuild::extract(root.path(), plan.clone(), &bytes)?.publish()?;
        let open = || VerifiedBuild::open_plan(root.path(), plan.clone());
        let first = open()?.probe_using(&|| true, None, run)?;
        let second = open()?.probe_using(&|| true, Some(first.evidence), run)?;
        assert_eq!(calls.get(), 1);
        let (other, archive) = crate::tests::fixture(b"changed library", false)?;
        StagedBuild::extract(root.path(), other.clone(), &archive)?.publish()?;
        let changed = VerifiedBuild::open_plan(root.path(), other)?;
        let third = changed.probe_using(&|| true, Some(second.evidence), run)?;
        assert_eq!(calls.get(), 2);
        #[cfg(target_os = "linux")]
        {
            let mut stale = third.evidence;
            stale.permissions.capabilities = crate::linux::FileCapabilities::Tun;
            third.build.probe_using(&|| true, Some(stale), run)?;
            assert_eq!(calls.get(), 3);
        }
        #[cfg(not(target_os = "linux"))]
        drop(third);
        Ok(())
    }

    #[test]
    fn cancel_after_extraction_and_local_open_skips_both_commands() -> Result<(), Box<dyn Error>> {
        let root = tempfile::tempdir()?;
        let (plan, bytes) = crate::tests::fixture(b"first", false)?;
        let stage = || StagedBuild::extract(root.path(), plan.clone(), &bytes);
        let candidate = stage()?;
        let executable = candidate.executable();
        let staged = candidate.install_if(&|| false, || true);
        assert_eq!(
            staged.err().map(|e| e.kind()),
            Some(io::ErrorKind::Interrupted)
        );
        assert!(!executable.exists());
        stage()?.publish()?;
        let build = VerifiedBuild::open_plan(root.path(), plan)?;
        let local = build.probe_if(&|| false);
        assert_eq!(
            local.err().map(|e| e.kind()),
            Some(io::ErrorKind::Interrupted)
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn cancels_only_the_running_probe() -> Result<(), Box<dyn Error>> {
        use crate::transfer::Transfers;
        let work = tempfile::tempdir()?;
        let mut jobs = Transfers::default();
        let kind = KernelKind::SingBox;
        let worker = jobs.subscribe(kind, 1).ok_or("missing worker")?;
        let guarded = std::sync::Mutex::new(jobs);
        let first = std::cell::Cell::new(true);
        let (ready, started) = std::sync::mpsc::sync_channel(0);
        let (done, cancelled) = std::sync::mpsc::sync_channel(0);
        let result = thread::scope(|scope| {
            let shared = &guarded;
            scope.spawn(move || {
                if started.recv_timeout(PROBE_TIMEOUT).is_ok() {
                    if let Ok(mut state) = shared.lock() {
                        assert!(state.cancel(kind, 1));
                        assert!(state.subscribe(kind, 2).is_some());
                    }
                    let _ = done.send(());
                }
            });
            run(
                Path::new("/bin/sleep"),
                work.path(),
                &["10"],
                PROBE_TIMEOUT,
                &|| {
                    if !first.replace(false) {
                        assert!(ready.send(()).is_ok());
                        assert!(cancelled.recv_timeout(PROBE_TIMEOUT).is_ok());
                    }
                    guarded.lock().is_ok_and(|state| state.active(worker))
                },
            )
        });
        assert_eq!(
            result.err().map(|e| e.kind()),
            Some(io::ErrorKind::Interrupted)
        );
        Ok(())
    }

    #[test]
    fn inherited_stdout_is_closed_before_return() -> Result<(), Box<dyn Error>> {
        use std::io::Write as _;
        const ROLE: &str = "ZEPHYR_PROBE_FIXTURE";
        let fixture = |role| -> io::Result<Command> {
            let mut cmd = Command::new(std::env::current_exe()?);
            cmd.args([
                "--exact",
                "probe::tests::inherited_stdout_is_closed_before_return",
                "--nocapture",
            ])
            .env(ROLE, role);
            Ok(cmd)
        };
        let wait_for = |path: &Path| -> io::Result<()> {
            let start = Instant::now();
            while !path.exists() {
                if start.elapsed() > PROBE_TIMEOUT {
                    return Err(io::ErrorKind::TimedOut.into());
                }
                thread::sleep(Duration::from_millis(10));
            }
            Ok(())
        };
        match std::env::var(ROLE).as_deref() {
            Ok("child") => {
                fixture("descendant")?.status()?;
                return Ok(());
            }
            Ok("descendant") => {
                fs::write("ready", [])?;
                wait_for(Path::new("return"))?;
                let closed = io::stdout().write_all(b"still alive\n").is_err();
                fs::write(if closed { "closed" } else { "leak" }, [])?;
                // The test harness itself tries to print a result to stdout.
                std::process::exit(0);
            }
            _ => {}
        }
        for cancel in [true, false] {
            let dir = tempfile::tempdir()?;
            let marker = |name| dir.path().join(name);
            let started = Instant::now();
            let result = bounded_output(
                fixture("child")?.current_dir(dir.path()),
                Duration::from_secs(2),
                &|| !cancel || !marker("ready").exists(),
            );
            let expected = if cancel {
                io::ErrorKind::Interrupted
            } else {
                io::ErrorKind::TimedOut
            };
            assert_eq!(result.err().map(|err| err.kind()), Some(expected));
            assert!(started.elapsed() < PROBE_TIMEOUT);
            assert!(marker("ready").exists());
            fs::write(marker("return"), [])?;
            wait_for(&marker("closed"))?;
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn version_output_is_bounded_and_never_returns_stderr() -> Result<(), Box<dyn Error>> {
        let success =
            version_output(Command::new("/bin/sh").args(["-c", "echo version; echo secret >&2"]))?;
        assert_eq!(success.stdout, b"version\n");
        assert!(success.stderr.is_empty());
        let flood = version_output(&mut Command::new("/usr/bin/yes"));
        assert_eq!(
            flood.err().map(|e| e.kind()),
            Some(io::ErrorKind::InvalidData)
        );
        let stalled = bounded_output(
            Command::new("/bin/sh").args(["-c", "exec >&-; exec /bin/sleep 10"]),
            Duration::from_millis(60),
            &|| true,
        );
        assert_eq!(
            stalled.err().map(|e| e.kind()),
            Some(io::ErrorKind::TimedOut)
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn reaps_stalled_probe_and_rejects_unsuccessful_exit() -> Result<(), Box<dyn Error>> {
        let work = tempfile::tempdir()?;
        let stalled = run(
            Path::new("/bin/sleep"),
            work.path(),
            &["10"],
            Duration::from_millis(50),
            &|| true,
        );
        assert_eq!(
            stalled.err().map(|error| error.kind()),
            Some(io::ErrorKind::TimedOut)
        );
        assert!(run(
            Path::new("/usr/bin/false"),
            work.path(),
            &[],
            PROBE_TIMEOUT,
            &|| true,
        )
        .is_err());
        Ok(())
    }

    #[test]
    #[ignore = "requires ZEPHYR_RELEASE_DIR with the official host archive"]
    fn official_xray_probe() -> Result<(), Box<dyn Error>> {
        let releases = std::env::var_os("ZEPHYR_RELEASE_DIR").ok_or("release dir")?;
        let plan = pinned_plan(KernelKind::Xray)?;
        let name = plan.url.path().rsplit('/').next().ok_or("no filename")?;
        let bytes = fs::read(Path::new(&releases).join(name))?;
        let root = tempfile::tempdir()?;
        let installed = StagedBuild::pinned(root.path(), plan.kind, &bytes)?.install()?;
        let reopened = VerifiedBuild::open(root.path(), plan.kind)?.probe()?;
        assert_eq!(installed.evidence, reopened.evidence);
        assert!(installed.evidence.features.advertised.is_none());
        assert_eq!(installed.evidence.features.identity.kind, KernelKind::Xray);
        #[cfg(feature = "xray")]
        {
            use std::collections::BTreeMap;
            use zephyr_kernel::xray::render::prepare;

            let input = r"
proxies:
  - {name: a, type: socks5, server: 192.0.2.1, port: 1080}
  - {name: b, type: socks5, server: 192.0.2.2, port: 1080}
proxy-groups:
  - {name: Pick, type: select, proxies: [a, b]}
  - {name: Both, type: load-balance, strategy: round-robin, proxies: [a, b]}
rules: ['DOMAIN,one.invalid,Pick','MATCH,Both']
";
            let endpoint = root.path().join("rpc");
            let render = |selected| {
                prepare(
                    input,
                    installed.evidence.features(),
                    7891,
                    cfg!(unix).then_some(endpoint.as_path()),
                    &BTreeMap::from([(0, selected)]),
                )
                .map_err(|_issue| "render")
            };
            let audited = render(1)?;
            let mut checked = reopened.check_xray(&audited, &|| true)?;
            assert!(checked.checked_xray(&audited));
            assert!(!checked.checked_xray(&render(0)?));
            assert!(checked.native_probes().is_none());
            assert!(!endpoint.exists());
            assert!(fs::read(checked.path())? == audited.bytes());
            let pins = checked.verify_for_admission()?;
            pins.confirm()?;
            checked.release_launch_files();
            fs::write(checked.path(), b"{}")?;
            assert!(pins.confirm().is_err());
            assert!(checked.run_command().is_err());
        }
        let data = installed.build.executable().with_file_name("geoip.dat");
        fs::remove_file(data)?;
        assert!(VerifiedBuild::open(root.path(), plan.kind).is_err());
        Ok(())
    }

    #[test]
    #[ignore = "requires ZEPHYR_RELEASE_DIR with the official host archive"]
    fn official_native_probe() -> Result<(), Box<dyn Error>> {
        let releases = std::env::var_os("ZEPHYR_RELEASE_DIR").ok_or("release dir")?;
        let plan = pinned_plan(KernelKind::SingBox)?;
        let name = plan.url.path().rsplit('/').next().ok_or("no filename")?;
        let bytes = fs::read(Path::new(&releases).join(name))?;
        let root = tempfile::tempdir()?;
        let installed = StagedBuild::pinned(root.path(), plan.kind, &bytes)?.install()?;
        let reopened = VerifiedBuild::open(root.path(), plan.kind)?.probe()?;
        assert_eq!(installed.evidence, reopened.evidence);
        assert_eq!(
            installed.build.identity(),
            &installed.evidence.features.identity
        );
        assert!(installed
            .evidence
            .features
            .advertised
            .as_ref()
            .is_some_and(|tags| tags.contains(&zephyr_kernel::Feature::ClashApi)));
        Ok(())
    }
}
