//! Offline replacement for an independently updated Linux primary. Keep the
//! original inode, including its permissions, in a private rollback directory.
use super::{name, open_root, Kernel, OrdinaryLaunch, Platform};
use rustix::fs::{renameat_with, RenameFlags};
use std::{
    fs::{self, File},
    io,
    os::unix::fs::PermissionsExt as _,
    path::Path,
};

impl OrdinaryLaunch {
    /// The caller owns start admission and explicit permission prompts. Never
    /// grant privileges on the strength of an archive digest or a version tag.
    pub fn restore_pinned(
        &self,
        home: &Path,
        exe: &Path,
        bundled: &Path,
        authorize: impl FnOnce(&Path) -> io::Result<()>,
        current: impl Fn() -> bool,
    ) -> io::Result<()> {
        let leaf = name(exe)?;
        let source = bundled.join(
            Kernel::default()
                .descriptor()
                .primary_binary_name(Platform::current()),
        );
        let input = Self::capture(bundled, &source)?;
        self.confirm(home, exe)?;
        let stage = tempfile::Builder::new()
            .prefix("before-protected-tun-")
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in(home)?;
        let candidate = stage.path().join(leaf);
        {
            use std::io::Read as _;
            let mut output = File::create_new(&candidate)?;
            io::copy(
                &mut (&input.executable).take(crate::MAX_UNPACKED + 1),
                &mut output,
            )?;
            output.set_permissions(fs::Permissions::from_mode(0o700))?;
            output.sync_all()?;
        }
        input.confirm(bundled, &source)?;
        Self::check_pinned(stage.path(), &candidate)?;
        if !current() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        authorize(&candidate)?;
        Self::check_pinned(stage.path(), &candidate)?;
        let private = open_root(stage.path())?;
        self.confirm(home, exe)?;
        if !current() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        renameat_with(&private, leaf, &self.home, leaf, RenameFlags::EXCHANGE)?;
        let _backup = stage.keep();
        private.sync_all()?;
        self.home.sync_all()?;
        Self::check_pinned(home, exe)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::invalid;

    #[test]
    fn invalid_bundle_cannot_prompt_or_replace_the_installed_core() -> io::Result<()> {
        let home = tempfile::tempdir()?;
        let bundle = tempfile::tempdir()?;
        let exe = home.path().join("zephyr-mihomo");
        fs::write(&exe, b"local")?;
        fs::write(bundle.path().join("zephyr-mihomo"), b"invalid")?;
        let old = OrdinaryLaunch::capture(home.path(), &exe)?;
        let mut prompted = false;
        assert!(old
            .restore_pinned(
                home.path(),
                &exe,
                bundle.path(),
                |_| {
                    prompted = true;
                    Ok(())
                },
                || true
            )
            .is_err());
        assert!(!prompted);
        old.confirm(home.path(), &exe)?;
        assert_eq!(fs::read_dir(home.path())?.count(), 1);
        Ok(())
    }

    #[test]
    #[ignore = "requires ZEPHYR_RELEASE_DIR containing pinned mihomo"]
    fn official_offline_restore_keeps_the_original_and_honors_stop() -> io::Result<()> {
        let home = tempfile::tempdir()?;
        let bundle = tempfile::tempdir()?;
        let releases = std::env::var_os("ZEPHYR_RELEASE_DIR").ok_or_else(invalid)?;
        fs::copy(
            Path::new(&releases).join("mihomo"),
            bundle.path().join("zephyr-mihomo"),
        )?;
        let exe = home.path().join("zephyr-mihomo");
        fs::write(&exe, b"independently updated")?;
        let old = OrdinaryLaunch::capture(home.path(), &exe)?;
        let active = std::cell::Cell::new(true);
        let result = old.restore_pinned(
            home.path(),
            &exe,
            bundle.path(),
            |_| {
                active.set(false);
                Ok(())
            },
            || active.get(),
        );
        assert_eq!(
            result.err().map(|e| e.kind()),
            Some(io::ErrorKind::Interrupted)
        );
        old.confirm(home.path(), &exe)?;
        old.restore_pinned(home.path(), &exe, bundle.path(), |_| Ok(()), || true)?;
        OrdinaryLaunch::check_pinned(home.path(), &exe)?;
        let backup = fs::read_dir(home.path())?
            .flatten()
            .find(|item| item.path().is_dir())
            .ok_or_else(invalid)?;
        assert_eq!(
            fs::read(backup.path().join("zephyr-mihomo"))?,
            b"independently updated"
        );
        Ok(())
    }
}
