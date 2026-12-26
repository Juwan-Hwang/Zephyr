//! A missing leaf may be restored from an authenticated copy only after
//! retirement. Never replace a draft or create an unverified parent tree.
use crate::{invalid, private::identity, provider_file::open_below, ProviderFile};
use sha2::{Digest as _, Sha256};
use std::{
    fs::File,
    io::{self, Write as _},
    os::{fd::AsRawFd as _, unix::fs::MetadataExt as _},
    path::Path,
};

pub(super) struct Leaf {
    live: Option<ProviderFile>,
    parent: File,
    digest: [u8; 32],
}

fn parent(home: &Path, relative: &str) -> io::Result<File> {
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
        if identity(&self.parent)? != identity(&parent(home, relative)?)? {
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
        // Resolve both paths through the held directory. A parent rename
        // cannot redirect either the write or the no-replace publication.
        let dir = std::path::PathBuf::from(format!("/proc/self/fd/{}", self.parent.as_raw_fd()));
        let leaf = relative.rsplit('/').next().ok_or_else(invalid)?;
        let mut temp = tempfile::NamedTempFile::new_in(&dir)?;
        temp.write_all(bytes)?;
        temp.as_file().sync_all()?;
        self.confirm(home, relative)?;
        if !active() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let installed = temp
            .persist_noclobber(dir.join(leaf))
            .map_err(|e| e.error)?;
        self.parent.sync_all()?;
        let file = ProviderFile::verify(home, relative, self.digest, active)?;
        file.require_private()?;
        if !file.same_file(&installed)?
            || identity(&self.parent)? != identity(&parent(home, relative)?)?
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
    use std::{fs, os::unix::fs::symlink};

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

    #[test]
    fn only_the_pinned_missing_leaf_can_be_published() -> io::Result<()> {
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
