//! Run only verified, locally pinned programs, with a private working directory.
use crate::{invalid, StagedBuild, VerifiedBuild};
use std::{
    fs,
    io::{self, Read as _},
    path::Path,
    process::{Child, Command, Output, Stdio},
    thread,
    time::{Duration, Instant},
};
use zephyr_kernel::{singbox::BuildFeatures, BuildIdentity};

const PROBE_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_OUTPUT: u64 = 16 * 1024;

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
    #[must_use]
    pub const fn features(&self) -> &BuildFeatures {
        &self.features
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Permissions {
    #[cfg(target_os = "linux")]
    capabilities: crate::linux::FileCapabilities,
}

fn permissions(dir: &Path, plan: &zephyr_kernel::dist::InstallPlan) -> io::Result<Permissions> {
    let file = crate::verify_files(dir, plan)?;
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
        let dir = self.publish()?;
        Ok(ProbedBuild {
            build: VerifiedBuild {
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
        self.probe_using(active, prior, |build| {
            let home = build
                .dir
                .parent()
                .and_then(Path::parent)
                .ok_or_else(invalid)?;
            probe(&build.executable(), build.identity(), home, active)
        })
    }

    fn probe_using(
        self,
        active: &dyn Fn() -> bool,
        prior: Option<ProbeEvidence>,
        run_probe: impl FnOnce(&Self) -> io::Result<BuildFeatures>,
    ) -> io::Result<ProbedBuild> {
        check_active(active)?;
        let permissions = permissions(&self.dir, &self.plan)?;
        check_active(active)?;
        let evidence = if let Some(cached) = prior.filter(|proof| {
            proof.features.identity == self.identity && proof.permissions == permissions
        }) {
            cached
        } else {
            ProbeEvidence {
                features: run_probe(&self)?,
                permissions,
            }
        };
        Ok(ProbedBuild {
            build: self,
            evidence,
        })
    }
}

fn check_active(active: &dyn Fn() -> bool) -> io::Result<()> {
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
    let absolute = executable.canonicalize()?;
    let work = crate::private_workspace(home, ".probe-")?;
    let output = run(&absolute, work.path(), &["version"], PROBE_TIMEOUT, active)?;
    check_active(active)?;
    let version = std::str::from_utf8(&output.stdout).map_err(|_encoding| invalid())?;
    let features =
        BuildFeatures::parse(version, identity, std::env::consts::ARCH).ok_or_else(invalid)?;
    fs::write(work.path().join("minimal.json"), b"{}")?;
    run(
        &absolute,
        work.path(),
        &["check", "-c", "minimal.json"],
        PROBE_TIMEOUT,
        active,
    )?;
    check_active(active)?;
    Ok(features)
}

fn run(
    executable: &Path,
    cwd: &Path,
    args: &[&str],
    timeout: Duration,
    active: &dyn Fn() -> bool,
) -> io::Result<Output> {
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

fn bounded_output(
    command: &mut Command,
    timeout: Duration,
    active: &dyn Fn() -> bool,
) -> io::Result<Output> {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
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
fn collect(child: &mut Child, timeout: Duration, active: &dyn Fn() -> bool) -> io::Result<Output> {
    use rustix::fs::{fcntl_getfl, fcntl_setfl, OFlags};
    let started = Instant::now();
    let pipe = child.stdout.take().ok_or_else(invalid)?;
    fcntl_setfl(&pipe, fcntl_getfl(&pipe)? | OFlags::NONBLOCK)?;
    let mut reader = pipe.take(MAX_OUTPUT + 1);
    let mut stdout = Vec::new();
    loop {
        check_active(active)?;
        let remaining = timeout.saturating_sub(started.elapsed());
        if remaining.is_zero() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        match reader.read_to_end(&mut stdout) {
            Ok(_) if reader.limit() == 0 => return Err(invalid()),
            Ok(_) => {
                if let Some(status) = child.try_wait()? {
                    return Ok(Output {
                        status,
                        stdout,
                        stderr: Vec::new(),
                    });
                }
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
            Err(error) => return Err(error),
        }
        thread::sleep(remaining.min(Duration::from_millis(10)));
    }
}

#[cfg(not(unix))]
use std::sync::mpsc;

#[cfg(not(unix))]
fn collect(child: &mut Child, timeout: Duration, active: &dyn Fn() -> bool) -> io::Result<Output> {
    let started = Instant::now();
    let pipe = child.stdout.take().ok_or_else(invalid)?;
    let (sender, reader) = mpsc::sync_channel(1);
    thread::Builder::new().spawn(move || {
        let mut bytes = Vec::new();
        let read = pipe.take(MAX_OUTPUT + 1).read_to_end(&mut bytes);
        let _ = sender.send(read.map(|_| bytes));
    })?;
    let mut stdout = None;
    loop {
        check_active(active)?;
        let remaining = timeout.saturating_sub(started.elapsed());
        if remaining.is_zero() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        let step = remaining.min(Duration::from_millis(10));
        if stdout.is_none() {
            match reader.recv_timeout(step) {
                Ok(Ok(bytes)) if bytes.len() as u64 <= MAX_OUTPUT => stdout = Some(bytes),
                Ok(Err(error)) => return Err(error),
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Ok(Ok(_)) | Err(mpsc::RecvTimeoutError::Disconnected) => return Err(invalid()),
            }
        }
        if let Some(status) = child.try_wait()? {
            return Ok(Output {
                status,
                stdout: stdout.ok_or_else(invalid)?,
                stderr: Vec::new(),
            });
        }
        thread::sleep(step);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::error::Error;
    use zephyr_kernel::{extension::pinned_plan, KernelKind};

    #[test]
    fn unchanged_build_reuses_only_matching_process_evidence() -> Result<(), Box<dyn Error>> {
        let root = tempfile::tempdir()?;
        let calls = std::cell::Cell::new(0);
        let run = |build: &VerifiedBuild| {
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
            Path::new("/bin/false"),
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
            .is_some_and(|tags| tags.contains(&zephyr_kernel::singbox::Feature::ClashApi)));
        Ok(())
    }
}
