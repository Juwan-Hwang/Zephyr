//! A command is data. Only the host opens files, installs platform process
//! attributes and starts the program. A privileged host builds its own spec.
use std::ffi::OsString;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KernelPaths {
    pub exe: PathBuf,
    pub home: PathBuf,
    pub canonical: PathBuf,
    pub rendered: PathBuf,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LaunchMode<'a> {
    Run,
    Check,
    /// Check a staged file in the original home with the actual launch flags.
    CheckCandidate(&'a Path),
    /// Check a temporary config with the caller's working directory.
    ValidateFile(&'a Path),
    /// Fixed host-owned arguments only. No user flags cross this boundary.
    Privileged,
}

#[derive(Clone, PartialEq, Eq)]
pub struct LaunchSpec {
    pub program: PathBuf,
    pub args: Vec<OsString>,
    pub cwd: Option<PathBuf>,
    pub env: Vec<(OsString, OsString)>,
}

/// An adapter-owned command and the only managed document it may open.
/// All paths are resolved by the host. Native imports have no privileged mode.
pub struct PrivilegedCommand {
    pub config: PathBuf,
    pub launch: LaunchSpec,
}

impl crate::KernelKind {
    /// No translation, parsing or desktop dependency on the service side.
    pub fn privileged_command(
        self,
        exe: &Path,
        home: &Path,
    ) -> Result<PrivilegedCommand, crate::LaunchError> {
        use crate::{Kernel, LaunchError};
        if !exe.is_absolute() || !home.is_absolute() || exe.file_name().is_none() {
            return Err(LaunchError::InvalidConfigPath);
        }
        match self {
            Self::Xray => Err(LaunchError::InvalidConfigPath),
            Self::Mihomo => {
                let adapter = Kernel::default();
                let paths = adapter.paths(exe, home);
                Ok(PrivilegedCommand {
                    launch: adapter.launch(&paths, LaunchMode::Privileged, &[])?,
                    config: paths.rendered,
                })
            }
            Self::SingBox => {
                let probe = self
                    .extension_probe()
                    .ok_or(LaunchError::InvalidConfigPath)?;
                Ok(PrivilegedCommand {
                    config: home.join(probe.filename),
                    launch: LaunchSpec {
                        program: exe.to_owned(),
                        args: probe.run_args.iter().map(OsString::from).collect(),
                        cwd: Some(home.to_owned()),
                        env: Vec::new(),
                    },
                })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::KernelKind;
    use std::path::Path;

    #[test]
    fn privileged_commands_use_exact_adapter_arguments_in_a_separate_home(
    ) -> Result<(), crate::LaunchError> {
        let root =
            std::env::current_dir().map_err(|_error| crate::LaunchError::InvalidConfigPath)?;
        let exe = root.join("bin with spaces").join("exe");
        let home = root.join("private run");
        for (kind, file, args) in [
            (
                KernelKind::Mihomo,
                "run_config.yaml",
                &["-d", ".", "-f", "run_config.yaml"][..],
            ),
            (
                KernelKind::SingBox,
                "config.json",
                &["run", "-c", "config.json"][..],
            ),
        ] {
            let command = kind.privileged_command(&exe, &home)?;
            assert_eq!(command.config, home.join(file));
            assert_eq!(command.launch.program, exe);
            assert_eq!(command.launch.cwd.as_ref(), Some(&home));
            assert_eq!(command.launch.args, args);
            assert!(command.launch.env.is_empty());
            assert!(kind
                .privileged_command(Path::new("caller.exe"), &home)
                .is_err());
            assert!(kind.privileged_command(&exe, Path::new(".")).is_err());
        }
        Ok(())
    }
}
