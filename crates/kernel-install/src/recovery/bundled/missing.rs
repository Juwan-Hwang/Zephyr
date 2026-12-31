//! A missing leaf may be restored from an authenticated copy only after
//! retirement. Never replace a draft or create an unverified parent tree.
use super::directory_id;
use crate::{invalid, provider_file::open_below, ProviderFile};
use aes_gcm::aead::Generate as _;
use sha2::{Digest as _, Sha256};
use std::{
    fs::File,
    io::{self, Write as _},
    path::Path,
};

pub(super) struct Leaf {
    live: Option<ProviderFile>,
    parent: File,
    digest: [u8; 32],
}

#[cfg(unix)]
fn parent(home: &Path, relative: &str) -> io::Result<File> {
    use std::os::unix::fs::MetadataExt as _;
    let dir = if let Some((path, _)) = relative.rsplit_once('/') {
        open_below(home, path)?
    } else {
        super::open_root(home)?
    };
    let metadata = dir.metadata()?;
    if !metadata.is_dir()
        || metadata.uid() != rustix::process::geteuid().as_raw()
        || metadata.mode() & 0o022 != 0
    {
        return Err(invalid());
    }
    Ok(dir)
}

#[cfg(windows)]
fn parent(home: &Path, relative: &str) -> io::Result<File> {
    crate::provider_file::held_path(home, relative)?
        .parent()?
        .try_clone()
}

fn staging_name() -> io::Result<String> {
    let id = <[u8; 16]>::try_generate().map_err(|_rng| invalid())?;
    Ok(format!(".restore-{}", hex::encode(id)))
}

/// The trial has no on-disk name before promotion. Unlike Linux's `O_TMPFILE`,
/// these platforms need a short-lived exclusive file for the final rename.
#[cfg(any(test, not(target_os = "linux")))]
pub(super) struct Trial {
    directory: (u64, u64),
    bytes: std::sync::Arc<[u8]>,
}

#[cfg(any(test, not(target_os = "linux")))]
impl Trial {
    pub(super) fn new(home: &File, bytes: std::sync::Arc<[u8]>) -> io::Result<Self> {
        let trial = Self {
            directory: directory_id(home)?,
            bytes,
        };
        trial.confirm()?;
        Ok(trial)
    }

    pub(super) fn confirm(&self) -> io::Result<()> {
        if !(1..=crate::recovery::codec::DOCUMENT).contains(&self.bytes.len()) {
            return Err(invalid());
        }
        Ok(())
    }

    pub(super) fn publish(self, dir: &File, rendered: &Path) -> io::Result<File> {
        let home = rendered.parent().ok_or_else(invalid)?;
        let name = super::name(rendered)?;
        let confirm = || {
            if self.directory != directory_id(dir)?
                || self.directory != directory_id(&parent(home, name)?)?
            {
                return Err(invalid());
            }
            Ok(())
        };
        confirm()?;
        let installed = publish(
            dir,
            #[cfg(windows)]
            home,
            name,
            &self.bytes,
            confirm,
        )?;
        let digest = Sha256::digest(&self.bytes).into();
        let current = ProviderFile::verify(home, name, digest, &|| true)?;
        current.require_private()?;
        if !current.same_file(&installed)? {
            return Err(invalid());
        }
        confirm()?;
        Ok(installed)
    }
}

// Work relative to the original descriptor even if an ancestor is renamed.
// Never remove a replacement that has taken over the staging name.
#[cfg(unix)]
fn publish(
    dir: &File,
    relative: &str,
    bytes: &[u8],
    ready: impl FnOnce() -> io::Result<()>,
) -> io::Result<File> {
    use crate::private::identity;
    use rustix::fs::{openat, renameat_with, unlinkat, AtFlags, Mode, OFlags, RenameFlags};
    let leaf = relative.rsplit('/').next().ok_or_else(invalid)?;
    let name = staging_name()?;
    let flags = OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK;
    let mut file = File::from(openat(
        dir,
        &name,
        flags | OFlags::CREATE | OFlags::EXCL | OFlags::RDWR,
        Mode::RUSR | Mode::WUSR,
    )?);
    let original = |held: &File| -> io::Result<bool> {
        let current = File::from(openat(dir, &name, flags | OFlags::RDONLY, Mode::empty())?);
        Ok(identity(&current)? == identity(held)?)
    };
    let result = (|| -> io::Result<()> {
        file.write_all(bytes)?;
        file.sync_all()?;
        ready()?;
        if !original(&file)? {
            return Err(invalid());
        }
        renameat_with(dir, &name, dir, leaf, RenameFlags::NOREPLACE)?;
        Ok(())
    })();
    if let Err(error) = result {
        if original(&file).unwrap_or(false) {
            let _ = unlinkat(dir, &name, AtFlags::empty());
        }
        return Err(error);
    }
    dir.sync_all()?;
    Ok(file)
}

#[cfg(windows)]
fn publish(
    dir: &File,
    home: &Path,
    relative: &str,
    bytes: &[u8],
    ready: impl FnOnce() -> io::Result<()>,
) -> io::Result<File> {
    use crate::{provider_file::held_path, windows};
    let target = held_path(home, relative)?;
    if directory_id(target.parent()?)? != directory_id(dir)? {
        return Err(invalid());
    }
    let temp = target.path.with_file_name(staging_name()?);
    let mut file = windows::create_for_delivery(&temp)?;
    let result = (|| {
        windows::protect(&file)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        ready()?;
        target.confirm()?;
        windows::verify_file(&file)?;
        windows::publish_delivery(&file, &target.path)
    })();
    if let Err(error) = result {
        windows::dispose(&file)?;
        return Err(error);
    }
    let id = windows::verify_provider(&file)?;
    file.sync_all()?;
    drop(file);
    let current = open_below(home, relative)?;
    if windows::verify_provider(&current)? != id {
        return Err(invalid());
    }
    Ok(current)
}

impl Leaf {
    pub(super) fn pin(
        home: &Path,
        relative: &str,
        digest: [u8; 32],
        live: Option<ProviderFile>,
    ) -> io::Result<Self> {
        let pin = Self {
            parent: parent(home, relative)?,
            digest,
            live,
        };
        pin.confirm(home, relative)?;
        Ok(pin)
    }

    pub(super) const fn installed(&self) -> bool {
        self.live.is_some()
    }

    /// Admission uses strict confirmation. Only a rollback owner that has
    /// retired the previous process may reclassify a vanished leaf.
    pub(super) fn after_retirement(&mut self, home: &Path, relative: &str) -> io::Result<()> {
        match self.confirm(home, relative) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                self.live = None;
                self.confirm(home, relative)
            }
            result => result,
        }
    }

    pub(super) fn confirm(&self, home: &Path, relative: &str) -> io::Result<()> {
        if directory_id(&self.parent)? != directory_id(&parent(home, relative)?)? {
            return Err(invalid());
        }
        if let Some(file) = &self.live {
            return ProviderFile::confirm_batch(std::slice::from_ref(file), home);
        }
        match open_below(home, relative) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            _ => Err(invalid()),
        }
    }

    pub(super) fn install(
        &mut self,
        home: &Path,
        relative: &str,
        bytes: &[u8],
        active: &dyn Fn() -> bool,
    ) -> io::Result<()> {
        self.confirm(home, relative)?;
        if self.installed() {
            return Ok(());
        }
        if !active() || bytes.is_empty() || <[u8; 32]>::from(Sha256::digest(bytes)) != self.digest {
            return Err(invalid());
        }
        let installed = publish(
            &self.parent,
            #[cfg(windows)]
            home,
            relative,
            bytes,
            || {
                self.confirm(home, relative)?;
                if !active() {
                    return Err(io::ErrorKind::Interrupted.into());
                }
                Ok(())
            },
        )?;
        let file = ProviderFile::verify(home, relative, self.digest, active)?;
        file.require_private()?;
        if !file.same_file(&installed)?
            || directory_id(&self.parent)? != directory_id(&parent(home, relative)?)?
        {
            return Err(invalid());
        }
        self.live = Some(file);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn trial_bytes_stay_in_memory_until_exclusive_publication() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let other = tempfile::tempdir()?;
        let home = root.path();
        let dir = super::super::open_root(home)?;
        let other_dir = super::super::open_root(other.path())?;
        let draft = home.join("run_config.yaml");
        let redirected = other.path().join("run_config.yaml");
        let bytes = b"secret: synthetic".as_slice();
        let trial = || Trial::new(&dir, bytes.into());
        assert!(Trial::new(&dir, [].as_slice().into()).is_err());
        drop(trial()?);
        assert!(trial()?.publish(&dir, &redirected).is_err());
        assert!(trial()?.publish(&other_dir, &redirected).is_err());
        assert_eq!(other.path().read_dir()?.count(), 0);
        let first = trial()?;
        let second = trial()?;
        assert_eq!(home.read_dir()?.count(), 0);
        fs::write(&draft, b"draft")?;
        assert!(first.publish(&dir, &draft).is_err());
        assert_eq!(fs::read(&draft)?, b"draft");
        fs::remove_file(&draft)?;
        drop(second.publish(&dir, &draft)?);
        assert!(trial()?.publish(&dir, &draft).is_err());
        assert_eq!(fs::read(&draft)?, bytes);
        assert_eq!(home.read_dir()?.count(), 1);
        Ok(())
    }

    #[test]
    fn late_cancellation_or_concurrent_draft_never_publishes_the_copy() -> io::Result<()> {
        use std::cell::Cell;
        let root = tempfile::tempdir()?;
        let home = root.path();
        let rules = home.join("rules");
        fs::create_dir(&rules)?;
        let name = "rules/local.yaml";
        let path = home.join(name);
        let bytes = b"protected rules";
        let mut leaf = Leaf::pin(home, name, Sha256::digest(bytes).into(), None)?;
        let first = Cell::new(true);
        let cancelled = leaf.install(home, name, bytes, &|| first.replace(false));
        assert!(matches!(cancelled, Err(e) if e.kind() == io::ErrorKind::Interrupted));
        assert_eq!(rules.read_dir()?.count(), 0);
        first.set(true);
        let competing = leaf.install(home, name, bytes, &|| {
            first.replace(false) || fs::write(&path, b"draft").is_ok()
        });
        assert!(competing.is_err());
        assert_eq!(fs::read(&path)?, b"draft");
        assert_eq!(rules.read_dir()?.count(), 1);
        fs::remove_file(&path)?;
        leaf.install(home, name, bytes, &|| true)?;
        leaf.confirm(home, name)?;
        assert_eq!(fs::read(&path)?, bytes);
        assert_eq!(rules.read_dir()?.count(), 1);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn hot_restore_only_rebinds_absence_under_the_held_parent() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let home = root.path();
        let name = "rules/local.yaml";
        let path = home.join(name);
        let bytes = b"checked rules";
        let digest = Sha256::digest(bytes).into();
        fs::create_dir(home.join("rules"))?;
        fs::write(&path, bytes)?;
        let file = ProviderFile::verify(home, name, digest, &|| true)?;
        let mut leaf = Leaf::pin(home, name, digest, Some(file))?;
        fs::remove_file(&path)?;
        assert!(leaf.confirm(home, name).is_err());
        leaf.after_retirement(home, name)?;
        assert!(!leaf.installed());
        assert!(leaf.install(home, name, bytes, &|| false).is_err());
        assert!(!path.try_exists()?);
        leaf.install(home, name, bytes, &|| true)?;
        assert_eq!(fs::read(&path)?, bytes);
        fs::write(&path, b"draft")?;
        assert!(leaf.after_retirement(home, name).is_err());
        assert_eq!(fs::read(&path)?, b"draft");
        fs::rename(home.join("rules"), home.join("old"))?;
        fs::create_dir(home.join("rules"))?;
        assert!(leaf.after_retirement(home, name).is_err());
        assert!(!path.try_exists()?);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn only_the_pinned_missing_leaf_can_be_published() -> io::Result<()> {
        use std::os::unix::fs::symlink;
        let root = tempfile::tempdir()?;
        let home = root.path();
        let bytes = b"protected rules";
        let digest = Sha256::digest(bytes).into();
        let name = "rules/example.yaml";
        let path = home.join(name);
        let pin = || Leaf::pin(home, name, digest, None);
        assert!(pin().is_err());
        fs::create_dir(home.join("rules"))?;
        let mut missing = pin()?;
        let mut install = |body: &[u8], active: bool| missing.install(home, name, body, &|| active);
        assert!(install(bytes, false).is_err());
        assert!(install(b"modified", true).is_err());
        assert!(!path.try_exists()?);
        fs::write(&path, b"draft")?;
        assert!(install(bytes, true).is_err());
        assert_eq!(fs::read(&path)?, b"draft");
        fs::remove_file(&path)?;
        fs::rename(home.join("rules"), home.join("before"))?;
        symlink(home.join("before"), home.join("rules"))?;
        assert!(pin().is_err());
        assert!(install(bytes, true).is_err());
        fs::remove_file(home.join("rules"))?;
        fs::create_dir(home.join("rules"))?;
        assert!(install(bytes, true).is_err());
        let mut fresh = pin()?;
        fresh.install(home, name, bytes, &|| true)?;
        fresh.live.as_ref().ok_or_else(invalid)?.require_private()?;
        assert_eq!(fs::read(&path)?, bytes);
        fresh.confirm(home, name)?;
        Ok(())
    }
}
