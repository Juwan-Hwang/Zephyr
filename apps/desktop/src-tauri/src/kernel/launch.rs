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

/// Run the bundled check from the production home without replacing the live
/// document. The checked buffer stays with the caller. Never retain stdout or
/// stderr, both of which may contain user input and controller credentials.
pub(crate) fn check_candidate(
    exe: &std::path::Path,
    home: &std::path::Path,
    custom: &[String],
    bytes: &[u8],
    active: impl Fn() -> bool,
) -> std::io::Result<()> {
    use std::{
        io::ErrorKind,
        path::Path,
        process::Stdio,
        time::{Duration, Instant},
    };
    use zephyr_kernel::{Kernel, LaunchMode};

    if !active() {
        return Err(ErrorKind::Interrupted.into());
    }
    let name = format!(".zephyr-check-{}.yaml", uuid::Uuid::new_v4().simple());
    let kernel = Kernel::default();
    let spec = kernel
        .launch(
            &kernel.paths(exe, home),
            LaunchMode::CheckCandidate(Path::new(&name)),
            custom,
        )
        .map_err(|_args| ErrorKind::InvalidInput)?;
    let path = home.join(&name);
    let candidate = zephyr_kernel_install::PrivateCandidate::write(&path, bytes)?;
    if !active() {
        return Err(ErrorKind::Interrupted.into());
    }
    let mut cmd = command(&spec);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let child = super::supervisor::Supervisor::spawn(cmd)?;
    let until = Instant::now() + Duration::from_secs(30);
    loop {
        if !active() {
            return Err(ErrorKind::Interrupted.into());
        }
        if let Some(status) = child.try_wait()? {
            if !status.success() {
                return Err(ErrorKind::InvalidData.into());
            }
            break;
        }
        if Instant::now() >= until {
            return Err(ErrorKind::TimedOut.into());
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    if !active() {
        return Err(ErrorKind::Interrupted.into());
    }
    candidate.finish(bytes)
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
            501,
            Path::new("/Applications/Zephyr.app/Contents/MacOS/Zephyr"),
        )?;
        assert!(script.contains("</dev/null 2>&1 | ( /usr/bin/sudo -n -u '#501' -- "));
        assert!(script.contains("--kernel-filter-output; /bin/cat ) >/dev/null 2>&1"));
        assert!(!script.contains(">>"));
        commands.push_str(&script);
        insta::assert_snapshot!(commands);
        Ok(())
    }
}
