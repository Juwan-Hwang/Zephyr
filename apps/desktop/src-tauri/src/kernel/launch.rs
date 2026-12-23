//! Construct a process without performing any I/O. Job membership, process
//! groups, descriptor inheritance and log handles are installed by the caller.
use std::process::Command;
use zephyr_kernel::LaunchSpec;

pub(crate) fn command(spec: &LaunchSpec) -> Command {
    let mut cmd = Command::new(&spec.program);
    cmd.args(&spec.args);
    if let Some(cwd) = &spec.cwd {
        cmd.current_dir(cwd);
    }
    for (key, value) in &spec.env {
        cmd.env(key, value);
    }
    cmd
}

#[cfg(test)]
mod tests {
    use super::command;
    use std::fmt::Write as _;
    use std::path::Path;
    use zephyr_kernel::{Kernel, LaunchMode};

    #[test]
    fn legacy_commands() -> Result<(), Box<dyn std::error::Error>> {
        let kernel = Kernel::default();
        let paths = kernel.paths(
            Path::new("/test/core/zephyr-mihomo"),
            Path::new("/test/core"),
        );
        let mut commands = String::new();
        for (name, mode) in [
            ("run", LaunchMode::Run),
            ("check", LaunchMode::Check),
            (
                "prism",
                LaunchMode::ValidateFile(Path::new("/test/core/_prism_validate.yaml")),
            ),
        ] {
            let spec = kernel.launch(&paths, mode, &["-m".to_owned()])?;
            let cmd = command(&spec);
            writeln!(
                commands,
                "{name} {:?} {:?} {:?}",
                cmd.get_program(),
                cmd.get_args().collect::<Vec<_>>(),
                cmd.get_current_dir()
            )?;
        }
        let root = kernel.paths(
            Path::new("/test/user's core/zephyr-mihomo"),
            Path::new("/test/user's core"),
        );
        let script = crate::core_manager::core::tun_manager::privileged_script(
            "",
            &root,
            "/Library/Logs/Zephyr/test.log",
            501,
            Path::new("/Applications/Zephyr.app/Contents/MacOS/Zephyr"),
        )?;
        commands.push_str(&script);
        insta::assert_snapshot!(commands);
        Ok(())
    }
}
