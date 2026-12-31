//! An ordinary primary must still be the child started with the checked
//! program, working directory and argument vector. A PID or a matching path
//! alone never authorizes handoff, even for a privileged host process.
use super::{OwnedPid, PrimaryPeer, Process, ProcessRole};
use std::{path::Path, process::Command, sync::Arc};
use zephyr_kernel::{Kernel, LaunchSpec};
use zephyr_kernel_install::recovery::OrdinaryLaunch;

pub(super) struct Evidence {
    installed: OrdinaryLaunch,
    command: LaunchSpec,
}

impl Evidence {
    // Probes and unrelated children can run without a receipt. They can
    // never become the predecessor of an ordinary managed switch.
    pub(super) fn capture(command: &Command) -> Option<Self> {
        let home = command.get_current_dir()?;
        let program = Path::new(command.get_program());
        if command.get_envs().next().is_some() {
            return None;
        }
        Some(Self {
            installed: OrdinaryLaunch::capture(home, program).ok()?,
            command: LaunchSpec {
                program: program.to_owned(),
                cwd: Some(home.to_owned()),
                args: command.get_args().map(ToOwned::to_owned).collect(),
                env: Vec::new(),
            },
        })
    }
}

struct ChildImage {
    owner: OwnedPid,
    #[cfg(windows)]
    handle: std::os::windows::io::OwnedHandle,
}

impl ChildImage {
    fn capture(process: &Process) -> Option<Self> {
        #[cfg(target_os = "macos")]
        if !process.local() {
            return None;
        }
        #[cfg(windows)]
        let handle = {
            use std::os::windows::io::AsHandle as _;
            let super::ProcessHandle::Local(child) = &process.child else {
                return None;
            };
            child.as_handle().try_clone_to_owned().ok()?
        };
        let owner = process.identity?;
        (owner.pid == process.child.id()).then_some(Self {
            owner,
            #[cfg(windows)]
            handle,
        })
    }

    #[cfg(target_os = "linux")]
    fn matches(&self, expected: &LaunchSpec) -> bool {
        super::linux::owns_launch(self.owner, expected)
    }

    #[cfg(target_os = "macos")]
    fn matches(&self, expected: &LaunchSpec) -> bool {
        use super::macos_root::{image, process_info, uid};
        let user = uid();
        let current = || process_info(self.owner.pid) == Some((self.owner, user));
        user != 0
            && current()
            && expected
                .program
                .canonicalize()
                .is_ok_and(|path| image(self.owner.pid).as_ref() == Some(&path))
            && current()
    }

    #[cfg(windows)]
    fn matches(&self, expected: &LaunchSpec) -> bool {
        use crate::core_manager::core::core_process::win_stray::image_path;
        use std::os::windows::io::AsRawHandle as _;
        let handle = self.handle.as_raw_handle();
        super::windows::identity_handle(handle, self.owner.pid) == Some(self.owner)
            && expected.program.canonicalize().is_ok_and(|path| {
                image_path(handle)
                    .and_then(|p| p.canonicalize().ok())
                    .as_ref()
                    == Some(&path)
            })
    }
}

impl PrimaryPeer {
    pub(super) fn owns_launch(&self, expected: &LaunchSpec, standard: bool) -> bool {
        let Some(child) = self.process.upgrade() else {
            return false;
        };
        let (image, evidence, recovery_file) = {
            let Ok(process) = child.try_lock() else {
                return false;
            };
            if process.requested
                || process.checked.is_some()
                || !process.registration.as_ref().is_some_and(|r| {
                    r.kind == Kernel::default().kind()
                        && r.owner.run == self.run
                        && r.owner.role == ProcessRole::Primary
                })
            {
                return false;
            }
            let (Some(image), Some(evidence)) = (ChildImage::capture(&process), &process.ordinary)
            else {
                return false;
            };
            (image, Arc::clone(evidence), process.recovery_file.clone())
        };
        let mut command = expected.clone();
        if let Some(name) = recovery_file {
            let Some(operand) = command.args.last_mut() else {
                return false;
            };
            if !standard || *operand != "run_config.yaml" {
                return false;
            }
            *operand = name;
        }
        command == evidence.command
            && self.current()
            && image.matches(&command)
            && command
                .cwd
                .as_ref()
                .is_some_and(|home| evidence.installed.confirm(home, &command.program).is_ok())
            && self.current()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kernel::supervisor::{lock, ProcessOwner, Supervisor};
    use std::{fs, io, process::Stdio};
    use zephyr_kernel::Platform;

    #[test]
    fn handoff_requires_original_launch_and_live_primary() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let home = root.path().canonicalize()?;
        let kernel = Kernel::default();
        let program = home.join(kernel.descriptor().primary_binary_name(Platform::current()));
        #[cfg(unix)]
        let (source, args) = (std::path::PathBuf::from("/bin/sleep"), vec!["30".into()]);
        #[cfg(windows)]
        let (source, args) = (
            std::path::PathBuf::from(std::env::var_os("ComSpec").ok_or(io::ErrorKind::NotFound)?),
            vec!["/d".into(), "/q".into()],
        );
        fs::copy(&source, &program)?;
        let launch = LaunchSpec {
            program,
            args,
            cwd: Some(home.clone()),
            env: Vec::new(),
        };
        let mut command = crate::kernel::launch::command(&launch);
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let child = Supervisor::spawn(command)?;
        let (supervisor, _events) = Supervisor::channel();
        let owner = ProcessOwner::primary(19);
        let peer = child.primary_peer(owner.run);
        assert!(!peer.owns_launch(&launch, true));
        supervisor.register(&child, owner, kernel, None);
        assert!(peer.owns_launch(&launch, true));
        let other = child.primary_peer(ProcessOwner::primary(20).run);
        assert!(!other.owns_launch(&launch, true));
        let mut changed = launch.clone();
        changed.args.push("other".into());
        assert!(!peer.owns_launch(&changed, true));
        changed = launch.clone();
        changed.cwd = Some(home.join("other"));
        assert!(!peer.owns_launch(&changed, true));
        let original = child.identity().ok_or(io::ErrorKind::NotFound)?;
        lock(&child.0).identity = Some(OwnedPid {
            started_at: original.started_at + 1,
            ..original
        });
        assert!(!peer.owns_launch(&launch, true));
        lock(&child.0).identity = Some(original);
        assert!(peer.owns_launch(&launch, true));
        #[cfg(unix)]
        {
            fs::rename(&launch.program, home.join("old"))?;
            fs::copy(source, &launch.program)?;
            assert!(!peer.owns_launch(&launch, true));
        }
        child.terminate()?;
        assert!(!peer.owns_launch(&launch, true));
        Ok(())
    }
}
