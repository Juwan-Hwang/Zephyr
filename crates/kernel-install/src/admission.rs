//! Bind the slow content check to a short, handle-based admission pass.
//! Retain the handles until the journal crosses the handoff boundary.
use crate::{
    invalid,
    private::open_private,
    provider_file::{open_below, Version},
    VerifiedBuild,
};
use sha2::{Digest as _, Sha256};
use std::{
    fs::{self, File},
    io::{self, Read as _},
    path::{Path, PathBuf},
};

struct Held {
    file: File,
    name: String,
    version: Version,
    digest: [u8; 32],
    immutable: bool,
}

fn digest(file: &File) -> io::Result<[u8; 32]> {
    let mut input = file.try_clone()?;
    let mut hash = Sha256::new();
    let mut block = [0; 16 * 1024];
    loop {
        let read = input.read(&mut block)?;
        if read == 0 {
            break;
        }
        #[cfg(test)]
        HASHED.set(HASHED.get() + read as u64);
        hash.update(block.get(..read).ok_or_else(invalid)?);
    }
    Ok(hash.finalize().into())
}

// Windows open_below denies write and delete sharing. A Unix descriptor
// alone is not an immutable snapshot, even when ctime and mtime match.
#[cfg(windows)]
const fn protected(_: &File) -> bool {
    true
}

#[cfg(target_os = "linux")]
fn protected(file: &File) -> bool {
    use rustix::fs::{statx, AtFlags, StatxAttributes, StatxFlags};
    statx(file, "", AtFlags::EMPTY_PATH, StatxFlags::BASIC_STATS).is_ok_and(|stat| {
        stat.stx_attributes_mask.contains(StatxAttributes::VERITY)
            && stat.stx_attributes.contains(StatxAttributes::VERITY)
    })
}

#[cfg(not(any(windows, target_os = "linux")))]
const fn protected(_: &File) -> bool {
    false
}

/// Each digest must be taken on the very identity retained for launch.
/// Checking only before and after hashing would allow a transient rename.
#[derive(Clone, Copy)]
pub(crate) enum Pass<'a> {
    Full,
    Capture(&'a AdmissionFiles),
    Launch(&'a AdmissionFiles),
}

impl Pass<'_> {
    pub(crate) fn needs_digest(self, name: &str, file: &File) -> io::Result<bool> {
        let pins = match self {
            Self::Full => return Ok(true),
            Self::Capture(pins) | Self::Launch(pins) => pins,
        };
        let held = pins
            .held
            .iter()
            .find(|entry| entry.name == name)
            .ok_or_else(invalid)?;
        if Version::read(file)? != held.version {
            return Err(invalid());
        }
        Ok(matches!(self, Self::Capture(_)) || !held.immutable || !protected(&held.file))
    }
}

#[cfg(test)]
thread_local! {
    pub(crate) static HASHED: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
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
    /// Use independent pins from the install plan or staged input, not
    /// another reading of the same disk bytes. Capture still hashes every
    /// file against those pins on the retained identity before admission.
    pub(crate) fn directory<'a>(
        path: &Path,
        pins: impl Iterator<Item = (&'a str, [u8; 32])>,
    ) -> io::Result<Self> {
        Self::hold(path, pins.map(|(name, pin)| (name, Some(pin))), false)
    }

    pub(crate) fn snapshot(path: &Path, name: &str) -> io::Result<Self> {
        Self::hold(path, std::iter::once((name, None)), true)
    }

    fn hold<'a>(
        path: &Path,
        pins: impl Iterator<Item = (&'a str, Option<[u8; 32]>)>,
        private_snapshot: bool,
    ) -> io::Result<Self> {
        let mut files = Self {
            directory: path.to_owned(),
            held: Vec::new(),
            #[cfg(feature = "singbox")]
            cache: None,
            private_snapshot,
        };
        for (name, pin) in pins {
            let file = files.open(name)?;
            let version = Version::read(&file)?;
            let digest = match pin {
                Some(expected) => expected,
                None => digest(&file)?,
            };
            if Version::read(&file)? != version {
                return Err(invalid());
            }
            files.held.push(Held {
                immutable: !private_snapshot && protected(&file),
                file,
                name: name.to_owned(),
                version,
                digest,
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
    /// in-place edits. Only OS-protected contents may skip rehashing.
    pub fn confirm(&self) -> io::Result<()> {
        self.check_entries(|entry, current| {
            if !entry.immutable && digest(current)? != entry.digest {
                return Err(invalid());
            }
            Ok(())
        })
    }

    /// Reject changed paths before the launch verifier opens them. It reads
    /// mutable contents itself; the final confirmation still rehashes them.
    pub(crate) fn launch_pass(&self) -> io::Result<Pass<'_>> {
        self.check_entries(|_, _| Ok(()))?;
        Ok(Pass::Launch(self))
    }

    fn check_entries(&self, check: impl Fn(&Held, &File) -> io::Result<()>) -> io::Result<()> {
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
            let current = self.open(&entry.name)?;
            if Version::read(&current)? != entry.version {
                return Err(invalid());
            }
            check(entry, &current)?;
            if Version::read(&entry.file)? != entry.version {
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
        let pins = self
            .plan
            .files
            .iter()
            .map(|(name, hash)| {
                let mut pin = [0; 32];
                hex::decode_to_slice(hash.as_str(), &mut pin).map_err(|_hex| invalid())?;
                Ok((name.as_str(), pin))
            })
            .collect::<io::Result<Vec<_>>>()?;
        AdmissionFiles::directory(&self.dir, pins.into_iter())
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
        let hold = || {
            let pin = Sha256::digest(fs::read(&path)?).into();
            AdmissionFiles::directory(dir.path(), std::iter::once(("config", pin)))
        };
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
