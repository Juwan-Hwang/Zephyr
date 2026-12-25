//! A reload is a replacement in the running process's checked directory.
//! Pin both sides of the rename and every shared dependency across admission.
use super::{invalid, CheckPolicy, CheckedConfig};
use crate::ProviderFile;
use sha2::{Digest as _, Sha256};
use std::{
    fs,
    io::{self, Write as _},
    os::unix::fs::MetadataExt as _,
    path::Path,
    sync::Arc,
};
use tempfile::NamedTempFile;
use zephyr_kernel::{extension::pinned_plan, managed::PendingSignal, KernelKind};

/// A failed directory sync after rename cannot be reported as a rejection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SignalWrite {
    Installed,
    DurabilityUnknown,
}

/// No launch authority. Dropping a superseded preparation removes only its
/// unique temporary file. The host owns serialization through reconciliation.
pub struct StagedSignal {
    owner: Arc<CheckedConfig>,
    candidate: Arc<PendingSignal>,
    file: NamedTempFile,
    fence: Vec<ProviderFile>,
}

fn bind(
    home: &Path,
    name: &str,
    digest: [u8; 32],
    active: &dyn Fn() -> bool,
) -> io::Result<ProviderFile> {
    let file = ProviderFile::verify(home, name, digest, active)?;
    if home.join(name).symlink_metadata()?.mode() & 0o7777 != 0o600 {
        return Err(invalid());
    }
    Ok(file)
}

fn temporary(
    home: &Path,
    bytes: &[u8],
    active: &dyn Fn() -> bool,
) -> io::Result<(NamedTempFile, ProviderFile)> {
    let mut file = NamedTempFile::new_in(home)?;
    file.write_all(bytes)?;
    file.as_file().sync_all()?;
    let name = file
        .path()
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(invalid)?;
    let proof = bind(home, name, Sha256::digest(bytes).into(), active)?;
    Ok((file, proof))
}

impl CheckedConfig {
    /// Blocking preparation only. Check the actual running files, not the
    /// initial config digest, which is stale after the first successful HUP.
    pub fn stage_signal(
        self: &Arc<Self>,
        candidate: Arc<PendingSignal>,
        active: &dyn Fn() -> bool,
    ) -> io::Result<StagedSignal> {
        let previous = candidate.previous();
        let plan = &self.probed.build.plan;
        if !matches!(self.policy, CheckPolicy::Managed)
            || plan.kind != KernelKind::SingBox
            || plan.version.version.to_string() != "1.14.10"
            || *plan != pinned_plan(plan.kind).map_err(|_error| invalid())?
            || previous.build() != self.probed.evidence.features()
            || previous.files().len() != self.candidate.dependencies.len()
        {
            return Err(invalid());
        }
        super::check_active(active)?;
        self.probed.verify_check_build(self.policy)?;
        self.verify_runtime_cache()?;
        let home = self.working_directory();
        let metadata = home.symlink_metadata()?;
        if !metadata.is_dir() || metadata.mode() & 0o7777 != 0o700 {
            return Err(invalid());
        }
        let mut fence = vec![bind(
            home,
            self.candidate.filename,
            Sha256::digest(previous.bytes()).into(),
            active,
        )?];
        for (name, bound) in &self.candidate.dependencies {
            let bytes = previous.files().get(name).ok_or_else(invalid)?;
            if <[u8; 32]>::from(Sha256::digest(bytes)) != bound.digest {
                return Err(invalid());
            }
            fence.push(bind(home, name, bound.digest, active)?);
        }
        let (file, staged) = temporary(home, candidate.next().bytes(), active)?;
        fence.push(staged);
        Ok(StagedSignal {
            owner: Arc::clone(self),
            candidate,
            file,
            fence,
        })
    }
}

impl StagedSignal {
    #[must_use]
    pub const fn candidate(&self) -> &Arc<PendingSignal> {
        &self.candidate
    }

    /// The caller holds exclusive publication rights for this process. An
    /// ordinary error means the live name has not been replaced.
    pub fn replace(self, owner: &Arc<CheckedConfig>) -> io::Result<SignalWrite> {
        if !Arc::ptr_eq(owner, &self.owner) {
            return Err(invalid());
        }
        let home = owner.working_directory();
        let directory = fs::File::open(home)?;
        owner.verify_runtime_cache()?;
        ProviderFile::confirm_batch(&self.fence, home)?;
        self.file
            .persist(owner.path())
            .map_err(|error| error.error)?;
        Ok(if directory.sync_all().is_ok() {
            SignalWrite::Installed
        } else {
            SignalWrite::DurabilityUnknown
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stale_or_replaced_preparations_cannot_overwrite_the_live_file() -> io::Result<()> {
        let home = tempfile::tempdir()?;
        let live = home.path().join("config.json");
        crate::write_new_private_file(&live, b"old")?;
        let current = bind(
            home.path(),
            "config.json",
            Sha256::digest(b"old").into(),
            &|| true,
        )?;
        let (staged, proof) = temporary(home.path(), b"next", &|| true)?;
        let fence = [current, proof];
        ProviderFile::confirm_batch(&fence, home.path())?;
        fs::write(staged.path(), b"edit")?;
        assert!(ProviderFile::confirm_batch(&fence, home.path()).is_err());
        drop(staged);
        assert_eq!(fs::read(&live)?, b"old");
        assert!(temporary(home.path(), b"cancel", &|| false).is_err());
        assert_eq!(fs::read_dir(home.path())?.count(), 1);
        let (other, _proof) = temporary(home.path(), b"old", &|| true)?;
        other.persist(live).map_err(|error| error.error)?;
        assert!(ProviderFile::confirm_batch(&fence[..1], home.path()).is_err());
        Ok(())
    }
}
