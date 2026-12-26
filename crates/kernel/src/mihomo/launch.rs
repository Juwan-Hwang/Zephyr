use crate::{KernelPaths, LaunchError, LaunchMode, LaunchSpec};
use std::ffi::OsString;
use std::path::Path;

/// The canonical file is local to the kernel's working directory. Preserve
/// the relative spelling on both launch and preflight, even with spaces or
/// non-UTF8 characters in the installation path.
#[must_use]
pub(super) fn paths(exe: &Path, home: &Path) -> KernelPaths {
    let config = home.join("run_config.yaml");
    KernelPaths {
        exe: exe.to_owned(),
        home: home.to_owned(),
        canonical: config.clone(),
        rendered: config,
    }
}

pub(super) fn spec(
    paths: &KernelPaths,
    mode: LaunchMode<'_>,
    custom: &[String],
) -> Result<LaunchSpec, LaunchError> {
    let filtered = super::DESCRIPTOR.filter_custom_args(custom)?;
    let mut args = Vec::<OsString>::new();
    let cwd = match mode {
        LaunchMode::ValidateFile(file) => {
            args.push("-t".into());
            args.push("-f".into());
            args.push(file.into());
            None
        }
        LaunchMode::Run
        | LaunchMode::Check
        | LaunchMode::CheckCandidate(_)
        | LaunchMode::Privileged => {
            if paths.rendered != paths.home.join("run_config.yaml")
                || paths.rendered != paths.canonical
            {
                return Err(LaunchError::InvalidConfigPath);
            }
            args.extend([OsString::from("-d"), OsString::from(".")]);
            let file = if let LaunchMode::CheckCandidate(file) = mode {
                let Some(id) = file
                    .to_str()
                    .and_then(|name| name.strip_prefix(".zephyr-check-"))
                    .and_then(|name| name.strip_suffix(".yaml"))
                else {
                    return Err(LaunchError::InvalidConfigPath);
                };
                if id.len() != 32 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
                    return Err(LaunchError::InvalidConfigPath);
                }
                file
            } else {
                Path::new("run_config.yaml")
            };
            if matches!(mode, LaunchMode::Check | LaunchMode::CheckCandidate(_)) {
                args.push("-t".into());
            }
            args.push("-f".into());
            args.push(file.into());
            if mode != LaunchMode::Privileged {
                args.extend(filtered.into_iter().map(OsString::from));
            }
            Some(paths.home.clone())
        }
    };
    Ok(LaunchSpec {
        program: paths.exe.clone(),
        args,
        cwd,
        env: Vec::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Kernel;

    #[test]
    fn all_launch_modes_reject_reserved_arguments_before_using_them() {
        let kernel = Kernel::default();
        let paths = kernel.paths(Path::new("/core/zephyr-mihomo"), Path::new("/core"));
        for mode in [
            LaunchMode::Run,
            LaunchMode::Check,
            LaunchMode::CheckCandidate(Path::new(
                ".zephyr-check-0123456789abcdef0123456789abcdef.yaml",
            )),
            LaunchMode::Privileged,
            LaunchMode::ValidateFile(&paths.canonical),
        ] {
            for &flag in kernel.descriptor().blocked_args {
                for args in [
                    vec![flag.to_owned(), "secret-value".to_owned()],
                    vec![format!("{flag}=secret-value")],
                ] {
                    let result = kernel.launch(&paths, mode, &args);
                    assert!(
                        matches!(&result, Err(LaunchError::BlockedArgument(key)) if key == flag)
                    );
                }
            }
        }
    }

    #[test]
    fn staged_check_only_changes_the_config_operand() -> Result<(), LaunchError> {
        let kernel = Kernel::default();
        let paths = kernel.paths(Path::new("/core/zephyr-mihomo"), Path::new("/core"));
        let file = ".zephyr-check-0123456789abcdef0123456789abcdef.yaml";
        let custom = ["-m".to_owned()];
        let staged = kernel.launch(&paths, LaunchMode::CheckCandidate(Path::new(file)), &custom)?;
        assert_eq!(staged.args, ["-d", ".", "-t", "-f", file, "-m"]);
        let mut standard = kernel.launch(&paths, LaunchMode::Check, &custom)?;
        for arg in &mut standard.args {
            if arg.as_os_str() == "run_config.yaml" {
                *arg = file.into();
            }
        }
        assert!(standard == staged);
        for invalid in [
            "../file",
            "run_config.yaml",
            ".zephyr-check-00.yaml",
            ".zephyr-check-0123456789abcd/../23456789abcdef.yaml",
        ] {
            assert!(matches!(
                kernel.launch(&paths, LaunchMode::CheckCandidate(Path::new(invalid)), &[]),
                Err(LaunchError::InvalidConfigPath)
            ));
        }
        Ok(())
    }

    #[test]
    fn privileged_launch_uses_only_the_managed_config() -> Result<(), LaunchError> {
        let kernel = Kernel::default();
        let mut paths = kernel.paths(Path::new("/core/zephyr-mihomo"), Path::new("/core"));
        let spec = kernel.launch(&paths, LaunchMode::Privileged, &["-m".to_owned()])?;
        assert_eq!(spec.args, ["-d", ".", "-f", "run_config.yaml"]);
        assert!(spec.env.is_empty());
        paths.rendered = "/other/file".into();
        assert!(matches!(
            kernel.launch(&paths, LaunchMode::Privileged, &[]),
            Err(LaunchError::InvalidConfigPath)
        ));
        Ok(())
    }
}
