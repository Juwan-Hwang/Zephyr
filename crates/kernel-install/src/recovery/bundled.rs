//! Evidence for a disruptive handoff from an ordinary, unprivileged primary.
//! Keep the actual file and working directory open across the admission wait.
//! Ordinary startup and PUT do not construct this object.
#[cfg(target_os = "linux")]
mod check;
#[cfg(target_os = "linux")]
pub use check::{BundledCheck, BundledDelivery};
mod image;
#[cfg(target_os = "linux")]
mod missing;
pub use image::{BundledImage, BundledReplay, BundledSource};

use super::{
    codec::{put, CONTEXT},
    snapshot::{directory_id, open_root},
};
use crate::{
    check_native_privileges, invalid, pinned_identity,
    provider_file::{open_below, Version},
    MAX_UNPACKED,
};
use sha2::{Digest as _, Sha256};
use std::{
    fs::File,
    io::{self, Read as _},
    path::Path,
};
use zephyr_kernel::{BuildIdentity, Kernel, KernelPaths, LaunchMode, LaunchSpec, Mihomo, Platform};

/// Only constructed from host paths, current arguments and an embedded pin.
/// Never reconstruct a command from an archived path or argument vector.
pub struct BundledLaunch {
    home: File,
    executable: File,
    version: Version,
    identity: BuildIdentity,
    paths: KernelPaths,
    run: LaunchSpec,
}

fn permissions(file: &File) -> io::Result<()> {
    let meta = file.metadata()?;
    if !meta.is_file() || !(1..=MAX_UNPACKED).contains(&meta.len()) {
        return Err(invalid());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if meta.uid() != rustix::process::geteuid().as_raw() || meta.mode() & 0o7122 != 0o100 {
            return Err(invalid());
        }
    }
    #[cfg(target_os = "linux")]
    if crate::linux::inspect(file)? == crate::linux::FileCapabilities::Tun {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(())
}

fn digest(file: &File, active: &dyn Fn() -> bool) -> io::Result<String> {
    let mut hash = Sha256::new();
    let mut input = file.take(MAX_UNPACKED + 1);
    let mut block = [0; 16384];
    loop {
        if !active() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let n = input.read(&mut block)?;
        if n == 0 {
            break;
        }
        hash.update(block.get(..n).ok_or_else(invalid)?);
    }
    if input.limit() == 0 {
        return Err(invalid());
    }
    Ok(hex::encode(hash.finalize()))
}

fn name(exe: &Path) -> io::Result<&str> {
    exe.file_name().and_then(|s| s.to_str()).ok_or_else(invalid)
}

impl BundledLaunch {
    pub fn verify(
        home: &Path,
        exe: &Path,
        custom: &[String],
        active: &dyn Fn() -> bool,
    ) -> io::Result<Self> {
        check_native_privileges()?;
        let kernel = Kernel::default();
        let filename = name(exe)?;
        if !home.is_absolute()
            || exe != home.join(filename)
            || !kernel
                .descriptor()
                .is_binary_file(filename, Platform::current())
        {
            return Err(invalid());
        }
        let paths = kernel.paths(exe, home);
        let run = kernel
            .launch(&paths, LaunchMode::Run, custom)
            .map_err(|_args| invalid())?;
        let directory = open_root(home)?;
        let executable = open_below(home, filename)?;
        permissions(&executable)?;
        let version = Version::read(&executable)?;
        let plan =
            Mihomo::installed_plan(&digest(&executable, active)?).map_err(|_pin| invalid())?;
        let launch = Self {
            home: directory,
            executable,
            version,
            identity: pinned_identity(&plan)?,
            paths,
            run,
        };
        launch.confirm()?;
        Ok(launch)
    }

    /// A short recheck for the admission lock, including an identical-byte
    /// replacement of either the executable or its containing directory.
    pub fn confirm(&self) -> io::Result<()> {
        check_native_privileges()?;
        let home = &self.paths.home;
        if directory_id(&self.home)? != directory_id(&open_root(home)?)?
            || Version::read(&self.executable)? != self.version
            || Version::read(&open_below(home, name(&self.paths.exe)?)?)? != self.version
        {
            return Err(invalid());
        }
        permissions(&self.executable)
    }

    #[must_use]
    pub const fn paths(&self) -> &KernelPaths {
        &self.paths
    }

    #[must_use]
    pub const fn run(&self) -> &LaunchSpec {
        &self.run
    }

    #[must_use]
    pub const fn identity(&self) -> &BuildIdentity {
        &self.identity
    }

    /// Comparison data only. Preserve non-UTF8 path bytes and flag boundaries.
    /// The ordinary adapter has no environment overrides.
    fn evidence(&self) -> io::Result<Vec<u8>> {
        if !self.run.env.is_empty() || self.run.cwd.as_ref() != Some(&self.paths.home) {
            return Err(invalid());
        }
        let mut bytes = Vec::new();
        put(
            &mut bytes,
            &serde_json::to_vec(&(&self.identity, directory_id(&self.home)?))
                .map_err(|_json| invalid())?,
        )?;
        for field in [
            self.run.program.as_os_str(),
            self.paths.home.as_os_str(),
            self.paths.rendered.as_os_str(),
        ]
        .into_iter()
        .chain(self.run.args.iter().map(std::ffi::OsString::as_os_str))
        {
            put(&mut bytes, field.as_encoded_bytes())?;
            if bytes.len() > CONTEXT {
                return Err(invalid());
            }
        }
        Ok(bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unpinned_or_uncontrolled_launch_is_never_restorable() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let filename = Kernel::default()
            .descriptor()
            .primary_binary_name(Platform::current());
        let path = root.path().join(filename);
        std::fs::write(&path, b"unverified")?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700))?;
        }
        let verify = |args: &[String]| BundledLaunch::verify(root.path(), &path, args, &|| true);
        assert!(verify(&[]).is_err());
        assert!(verify(&["--secret=private".to_owned()]).is_err());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o777))?;
            assert!(permissions(&File::open(&path)?).is_err());
        }
        Ok(())
    }
}
