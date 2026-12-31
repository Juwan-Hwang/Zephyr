//! A prepared ticket owns the private tree until the child takes it over.
use super::{ErrorCode, File, Process, VerifiedInputs};
use std::{
    fs::{DirBuilder, Permissions},
    io::{self, Write as _},
    os::unix::fs::{
        DirBuilderExt as _, MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _,
    },
    path::Path,
    process::{Child, Command, Stdio},
    sync::Mutex,
    time::{Duration, Instant},
};
use tempfile::TempDir;
use zephyr_kernel::LaunchSpec;

struct Snapshot {
    directory: TempDir,
    launch: LaunchSpec,
}

fn write(path: &Path, bytes: &[u8], mode: u32) -> io::Result<()> {
    let mut output = File::options()
        .create_new(true)
        .write(true)
        .mode(mode)
        .open(path)?;
    output.write_all(bytes)?;
    output.sync_all()
}

impl Snapshot {
    fn stage(parent: &Path, uid: u32, inputs: &VerifiedInputs) -> Result<Self, ErrorCode> {
        let meta = parent
            .symlink_metadata()
            .map_err(|_io| ErrorCode::Internal)?;
        if !meta.is_dir() || meta.uid() != uid || meta.mode() & 0o022 != 0 {
            return Err(ErrorCode::NotAuthorized);
        }
        let directory = tempfile::Builder::new()
            .prefix("zephyr-")
            .permissions(Permissions::from_mode(0o700))
            .tempdir_in(parent)
            .map_err(|_io| ErrorCode::Internal)?;
        let bin = directory.path().join("bin");
        let home = directory.path().join("home");
        let command = inputs.command(&bin, &home)?;
        for path in [&bin, &home] {
            DirBuilder::new()
                .mode(0o700)
                .create(path)
                .map_err(|_io| ErrorCode::Internal)?;
        }
        for (name, bytes) in inputs.members() {
            if Path::new(name).file_name() != Some(name.as_ref()) {
                return Err(ErrorCode::InvalidRequest);
            }
            let path = bin.join(name);
            let mode = if path == command.launch.program {
                0o700
            } else {
                0o600
            };
            write(&path, bytes, mode).map_err(|_io| ErrorCode::Internal)?;
        }
        write(&command.config, inputs.startup(), 0o600).map_err(|_io| ErrorCode::Internal)?;
        Ok(Self {
            directory,
            launch: command.launch,
        })
    }

    fn start(self, lease: File) -> Result<Hosted, ErrorCode> {
        let home = self.launch.cwd.ok_or(ErrorCode::Internal)?;
        let mut launch = Command::new(self.launch.program);
        #[cfg(target_os = "macos")]
        let guard = super::pf::Launch::prepare(&mut launch)?;
        let child = launch
            .args(self.launch.args)
            .current_dir(&home)
            .env_clear()
            .env("HOME", &home)
            .env("TMPDIR", &home)
            .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
            .envs(self.launch.env)
            .stdin(lease)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|_io| ErrorCode::LaunchFailed)?;
        Ok(Hosted {
            #[cfg(target_os = "macos")]
            guard,
            pid: child.id(),
            child: Mutex::new(child),
            _directory: self.directory,
        })
    }
}

pub struct Hosted {
    #[cfg(target_os = "macos")]
    guard: Option<super::pf::Launch>,
    pid: u32,
    child: Mutex<Child>,
    _directory: TempDir,
}

#[cfg(target_os = "macos")]
impl super::peer::Desktop {
    pub(super) fn serve_host(
        self,
        stream: super::UnixStream,
        session: super::Session<Hosted>,
    ) -> Result<(), super::FrameError> {
        self.serve(stream, session, |_, inputs| {
            let staged = Snapshot::stage(Path::new("/private/var/run"), 0, &inputs)?;
            Ok(move |lease| staged.start(lease))
        })
    }
}

impl Process for Hosted {
    #[cfg(target_os = "macos")]
    fn guard(
        action: crate::protocol::GuardAction,
        active: Option<&Self>,
        _sid: Option<&str>,
    ) -> Result<bool, ErrorCode> {
        super::pf::control(action, active.and_then(|core| core.guard.as_ref()))
    }
    fn pid(&self) -> u32 {
        self.pid
    }

    fn duplicate_for_client(&self) -> Result<u64, ErrorCode> {
        #[cfg(target_os = "macos")]
        if let Some((started, 0)) = super::peer::identity(self.pid) {
            if self.running()? {
                return Ok(started);
            }
        }
        Err(ErrorCode::LaunchFailed)
    }

    fn running(&self) -> Result<bool, ErrorCode> {
        let mut child = self.child.lock().map_err(|_lock| ErrorCode::Internal)?;
        Ok(child
            .try_wait()
            .map_err(|_io| ErrorCode::Internal)?
            .is_none())
    }

    fn stop_and_wait(&self) -> Result<(), ErrorCode> {
        let mut child = self.child.lock().map_err(|_lock| ErrorCode::Internal)?;
        stop(&mut child).map_err(|_io| ErrorCode::Internal)
    }
}

fn stop(child: &mut Child) -> io::Result<()> {
    if child.try_wait()?.is_some() {
        return Ok(());
    }
    child.kill()?;
    let start = Instant::now();
    while child.try_wait()?.is_none() {
        if start.elapsed() >= Duration::from_secs(5) {
            return Err(io::ErrorKind::TimedOut.into());
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    Ok(())
}

impl Drop for Hosted {
    fn drop(&mut self) {
        let child = self
            .child
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _stopped = stop(child);
    }
}

#[cfg(test)]
pub(super) fn check_staging(inputs: &VerifiedInputs) -> Result<(), ErrorCode> {
    let internal = |_io: io::Error| ErrorCode::Internal;
    let parent = tempfile::Builder::new()
        .permissions(Permissions::from_mode(0o700))
        .tempdir()
        .map_err(internal)?;
    let uid = parent.path().metadata().map_err(internal)?.uid();
    assert!(matches!(
        Snapshot::stage(parent.path(), uid ^ 1, inputs),
        Err(ErrorCode::NotAuthorized)
    ));
    let staged = Snapshot::stage(parent.path(), uid, inputs)?;
    let path = staged.directory.path().to_owned();
    let command = inputs.command(&path.join("bin"), &path.join("home"))?;
    assert!(command.launch == staged.launch);
    assert!(std::fs::read(&command.config).map_err(internal)? == inputs.startup());
    for (name, mode) in [
        (&path, 0o700),
        (&command.config, 0o600),
        (&staged.launch.program, 0o700),
    ] {
        assert_eq!(name.metadata().map_err(internal)?.mode() & 0o7777, mode);
    }
    for (name, data) in inputs.members() {
        assert!(std::fs::read(path.join("bin").join(name)).map_err(internal)? == data);
    }
    drop(staged);
    assert!(!path.try_exists().map_err(internal)?);
    Ok(())
}

#[cfg(test)]
#[test]
fn child_holds_the_lease_and_stop_reaps_before_cleanup() -> Result<(), ErrorCode> {
    let internal = |_io: io::Error| ErrorCode::Internal;
    let directory = tempfile::tempdir().map_err(internal)?;
    let path = directory.path().to_owned();
    let primary = tempfile::NamedTempFile::new().map_err(internal)?;
    let lease = File::open(primary.path()).map_err(internal)?;
    lease.lock().map_err(internal)?;
    let child = Snapshot {
        directory,
        launch: LaunchSpec {
            program: "/bin/sleep".into(),
            args: vec!["30".into()],
            cwd: Some(path.clone()),
            env: vec![],
        },
    }
    .start(lease)?;
    assert!(child.pid() > 1 && child.running()?);
    assert!(matches!(
        primary.as_file().try_lock(),
        Err(std::fs::TryLockError::WouldBlock)
    ));
    child.stop_and_wait()?;
    assert!(!child.running()?);
    drop(child);
    assert!(!path.try_exists().map_err(internal)?);
    primary.as_file().lock().map_err(internal)
}
