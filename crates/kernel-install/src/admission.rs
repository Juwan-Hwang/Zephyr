//! Bind the slow content check to a short, handle-based admission pass.
//! Retain the handles until the journal crosses the handoff boundary.
use crate::{
    invalid,
    private::open_private,
    provider_file::{open_below, Version},
    VerifiedBuild,
};
use std::{
    fs::{self, File},
    io,
    path::{Path, PathBuf},
};

struct Held {
    file: File,
    name: String,
    version: Version,
}

/// Only the installer can construct a set. It does not authorize launch.
pub struct AdmissionFiles {
    directory: PathBuf,
    held: Vec<Held>,
    #[cfg(feature = "singbox")]
    cache: Option<std::sync::Arc<crate::probe::CacheGuard>>,
    private_snapshot: bool,
}

impl AdmissionFiles {
    pub(crate) fn directory<'a>(
        path: &Path,
        names: impl Iterator<Item = &'a str>,
    ) -> io::Result<Self> {
        Self::hold(path, names, false)
    }

    pub(crate) fn snapshot(path: &Path, name: &str) -> io::Result<Self> {
        Self::hold(path, std::iter::once(name), true)
    }

    fn hold<'a>(
        path: &Path,
        names: impl Iterator<Item = &'a str>,
        private_snapshot: bool,
    ) -> io::Result<Self> {
        let mut files = Self {
            directory: path.to_owned(),
            held: Vec::new(),
            #[cfg(feature = "singbox")]
            cache: None,
            private_snapshot,
        };
        for name in names {
            let file = files.open(name)?;
            let version = Version::read(&file)?;
            files.held.push(Held {
                file,
                name: name.to_owned(),
                version,
            });
        }
        Ok(files)
    }

    fn open(&self, name: &str) -> io::Result<File> {
        if self.private_snapshot {
            open_private(&self.directory.join(name))
        } else {
            open_below(&self.directory, name)
        }
    }

    #[cfg(feature = "singbox")]
    pub(crate) fn with_cache(
        mut self,
        cache: Option<std::sync::Arc<crate::probe::CacheGuard>>,
    ) -> Self {
        self.cache = cache;
        self
    }

    /// Confirm all paths and handles, including replacement, chmod and
    /// in-place edits, without rehashing large binaries under host locks.
    pub fn confirm(&self) -> io::Result<()> {
        #[cfg(feature = "singbox")]
        if let Some(cache) = &self.cache {
            cache.confirm()?;
        }
        let metadata = self.directory.symlink_metadata()?;
        if !metadata.is_dir()
            || (!self.private_snapshot && fs::read_dir(&self.directory)?.count() != self.held.len())
        {
            return Err(invalid());
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt as _;
            if metadata.mode() & 0o7777 != 0o700 {
                return Err(invalid());
            }
        }
        for entry in &self.held {
            if Version::read(&self.open(&entry.name)?)? != entry.version
                || Version::read(&entry.file)? != entry.version
            {
                return Err(invalid());
            }
        }
        Ok(())
    }
}

impl VerifiedBuild {
    /// Capture before re-probing an archived build. The caller must verify
    /// its digests and permissions between capture and confirmation.
    pub fn hold_files(&self) -> io::Result<AdmissionFiles> {
        AdmissionFiles::directory(&self.dir, self.plan.files.keys().map(String::as_str))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_size_edits_replacements_and_extra_files_block_admission() -> io::Result<()> {
        let home = tempfile::tempdir()?;
        let dir = crate::private_workspace(home.path(), ".candidate-")?;
        let path = dir.path().join("config");
        crate::write_new_private_file(&path, b"before")?;
        let hold = || AdmissionFiles::directory(dir.path(), std::iter::once("config"));
        let guard = hold()?;
        guard.confirm()?;
        #[cfg(unix)]
        {
            fs::write(&path, b"edited")?;
            assert!(guard.confirm().is_err());
            let replaced = hold()?;
            fs::remove_file(&path)?;
            crate::write_new_private_file(&path, b"edited")?;
            assert!(replaced.confirm().is_err());
        }
        let extra = hold()?;
        crate::write_new_private_file(&dir.path().join("extra"), b"bytes")?;
        assert!(extra.confirm().is_err());
        Ok(())
    }
}
