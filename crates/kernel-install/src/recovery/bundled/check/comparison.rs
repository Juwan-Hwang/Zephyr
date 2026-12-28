//! Isolated comparison process. The receipt owns both the build lease and
//! the empty private working directory until the supervisor reaps the child.
use super::{isolated, Startup};
use crate::{invalid, private_workspace, recovery::BundledLaunch, ProbedBuild};
use std::{
    io,
    path::Path,
    process::{Command, Stdio},
    sync::Arc,
};
use zephyr_kernel::{comparison::ProbePath, BuildIdentity, KernelKind};

enum Binary {
    Bundled(Arc<BundledLaunch>),
    Extension(Arc<ProbedBuild>),
}

pub struct ProbeLaunch {
    binary: Binary,
    home: tempfile::TempDir,
    config: Startup,
}

fn require(active: &dyn Fn() -> bool) -> io::Result<()> {
    if active() {
        Ok(())
    } else {
        Err(io::ErrorKind::Interrupted.into())
    }
}

// Keep the adapter's arguments, replacing only its declared configuration
// file with the read-only descriptor inherited by this isolated process.
fn extension_command(build: &ProbedBuild, check: bool) -> io::Result<Command> {
    let spec = build
        .build
        .identity()
        .kind
        .extension_probe()
        .ok_or_else(invalid)?;
    let args = if check {
        spec.check_args
    } else {
        spec.run_args
    };
    let (file, prefix) = args.split_last().ok_or_else(invalid)?;
    if *file != spec.filename {
        return Err(invalid());
    }
    let mut command = Command::new(build.build.executable().canonicalize()?);
    command.args(prefix).arg(Startup::PATH);
    Ok(command)
}

impl ProbeLaunch {
    pub fn bundled(
        root: &Path,
        launch: Arc<BundledLaunch>,
        path: &ProbePath,
        port: u16,
        secret: &str,
        active: &dyn Fn() -> bool,
    ) -> io::Result<Self> {
        require(active)?;
        let bytes = path
            .config(KernelKind::Mihomo, port, secret)
            .ok_or_else(invalid)?;
        let home = private_workspace(root, ".probe-")?;
        isolated(&launch, home.path(), &bytes, active)?;
        Ok(Self {
            binary: Binary::Bundled(launch),
            home,
            config: Startup::new(&bytes)?,
        })
    }

    pub fn extension(
        root: &Path,
        build: Arc<ProbedBuild>,
        path: &ProbePath,
        port: u16,
        secret: &str,
        active: &dyn Fn() -> bool,
    ) -> io::Result<Self> {
        require(active)?;
        if build.evidence.features() != path.build() {
            return Err(invalid());
        }
        build.verify_ordinary()?;
        let bytes = path
            .config(build.build.identity().kind, port, secret)
            .ok_or_else(invalid)?;
        let home = private_workspace(root, ".probe-")?;
        let config = Startup::new(&bytes)?;
        let mut check = extension_command(&build, true)?;
        check
            .env_clear()
            .current_dir(home.path())
            .stdin(Stdio::null());
        crate::probe::isolated_check(&mut check, config.reader()?, active)?;
        Ok(Self {
            binary: Binary::Extension(build),
            home,
            config,
        })
    }

    #[must_use]
    pub fn identity(&self) -> &BuildIdentity {
        match &self.binary {
            Binary::Bundled(launch) => launch.identity(),
            Binary::Extension(build) => build.build.identity(),
        }
    }

    /// Recheck immediately before launch; no production args or environment.
    pub fn command(&self, active: &dyn Fn() -> bool) -> io::Result<Command> {
        require(active)?;
        let mut command = match &self.binary {
            Binary::Bundled(launch) => {
                launch.confirm()?;
                let mut command = Command::new(&launch.paths().exe);
                command.args(["-d", ".", "-f", Startup::PATH]);
                command
            }
            Binary::Extension(build) => {
                build.verify_ordinary()?;
                extension_command(build, false)?
            }
        };
        command
            .env_clear()
            .current_dir(self.home.path())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(self.config.reader()?);
        require(active)?;
        Ok(command)
    }
}
