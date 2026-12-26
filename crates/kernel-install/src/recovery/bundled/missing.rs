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

pub(super) struct Missing {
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

impl Missing {
    pub(super) fn pin(home: &Path, relative: &str, digest: [u8; 32]) -> io::Result<Self> {
        let pin = Self {
            parent: parent(home, relative)?,
            digest,
        };
        pin.confirm(home, relative)?;
        Ok(pin)
    }

    pub(super) fn confirm(&self, home: &Path, relative: &str) -> io::Result<()> {
        if identity(&self.parent)? != identity(&parent(home, relative)?)? {
            return Err(invalid());
        }
        match open_below(home, relative) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            _ => Err(invalid()),
        }
    }

    pub(super) fn install(
        &self,
        home: &Path,
        relative: &str,
        bytes: &[u8],
        active: &dyn Fn() -> bool,
    ) -> io::Result<ProviderFile> {
        self.confirm(home, relative)?;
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
        Ok(file)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::symlink};

    #[test]
    fn only_the_pinned_missing_leaf_can_be_published() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let home = root.path();
        let bytes = b"protected rules";
        let digest = Sha256::digest(bytes).into();
        let name = "rules/example.yaml";
        let path = home.join(name);
        let pin = || Missing::pin(home, name, digest);
        assert!(pin().is_err());
        fs::create_dir(home.join("rules"))?;
        let missing = pin()?;
        let install = |body: &[u8], active: bool| missing.install(home, name, body, &|| active);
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
        let fresh = pin()?;
        let file = fresh.install(home, name, bytes, &|| true)?;
        file.require_private()?;
        assert_eq!(fs::read(&path)?, bytes);
        assert!(fresh.confirm(home, name).is_err());
        Ok(())
    }
}
