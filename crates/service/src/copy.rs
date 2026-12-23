//! Keeping the service's copy of the core in step with the app's.
//!
//! The service never runs the core from the app's directory: it copies
//! `zephyr-mihomo.exe` into its own directory and runs the copy. The app's
//! file is then never locked by a running core, so the app (or its core
//! updater) can replace it at any time; the next start copies it again when
//! it changed.

use sha2::{Digest as _, Sha256};
use std::io::Write as _;
use std::path::Path;

/// Largest core accepted. The core is a few tens of megabytes.
pub const MAX_CORE_BYTES: u64 = 256 * 1024 * 1024;

/// Why a core could not be taken.
#[derive(Debug)]
pub enum CopyError {
    /// The source is not a Windows executable (no `MZ` header) or is too big.
    NotAnExecutable,
    /// Writing the copy failed.
    Io(std::io::Error),
}

impl std::fmt::Display for CopyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotAnExecutable => write!(f, "the core is not a Windows executable"),
            Self::Io(e) => write!(f, "copying the core failed: {e}"),
        }
    }
}

impl std::error::Error for CopyError {}

/// The outcome of [`install_core_copy`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoreCopy {
    /// SHA-256 of the core now in place, in lower-case hex.
    pub sha256: String,
    /// Whether the file was (re)written; false when it already matched.
    pub copied: bool,
}

/// SHA-256 of `bytes`, in lower-case hex.
#[must_use]
pub fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// Whether `bytes` can be a Windows executable worth running.
#[must_use]
pub fn looks_like_executable(bytes: &[u8]) -> bool {
    bytes.starts_with(b"MZ") && u64::try_from(bytes.len()).is_ok_and(|len| len <= MAX_CORE_BYTES)
}

/// Put `source` (the core's bytes, read once, so what is hashed is what is
/// written) at `dest`, unless the file there already has the same content.
/// The new file is written next to `dest` and renamed over it, so a failed
/// copy never leaves a half-written core behind.
///
/// # Errors
/// [`CopyError::NotAnExecutable`] for bytes that are no executable, or
/// [`CopyError::Io`] when the copy could not be written.
pub fn install_core_copy(source: &[u8], dest: &Path) -> Result<CoreCopy, CopyError> {
    if !looks_like_executable(source) {
        return Err(CopyError::NotAnExecutable);
    }
    let sha256 = sha256_hex(source);
    let current = std::fs::read(dest).ok().map(|bytes| sha256_hex(&bytes));
    if current.as_deref() == Some(sha256.as_str()) {
        return Ok(CoreCopy {
            sha256,
            copied: false,
        });
    }
    let dir = dest.parent().ok_or_else(|| {
        CopyError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "core copy has no parent directory",
        ))
    })?;
    std::fs::create_dir_all(dir).map_err(CopyError::Io)?;
    let staging = dest.with_extension("exe.new");
    let written = std::fs::File::create(&staging)
        .and_then(|mut file| {
            file.write_all(source)?;
            file.sync_all()
        })
        .and_then(|()| std::fs::rename(&staging, dest));
    if let Err(e) = written {
        let _ = std::fs::remove_file(&staging);
        return Err(CopyError::Io(e));
    }
    Ok(CoreCopy {
        sha256,
        copied: true,
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::{install_core_copy, looks_like_executable, sha256_hex, CopyError};

    #[test]
    fn the_copy_is_written_once_and_again_when_the_source_changes() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir
            .path()
            .join("core")
            .join("S-1-5-18")
            .join("zephyr-mihomo.exe");

        let first = install_core_copy(b"MZ one", &dest).unwrap();
        assert!(first.copied);
        assert_eq!(first.sha256, sha256_hex(b"MZ one"));
        assert_eq!(std::fs::read(&dest).unwrap(), b"MZ one");

        let same = install_core_copy(b"MZ one", &dest).unwrap();
        assert!(!same.copied);

        let changed = install_core_copy(b"MZ two", &dest).unwrap();
        assert!(changed.copied);
        assert_eq!(std::fs::read(&dest).unwrap(), b"MZ two");
        assert!(!dest.with_extension("exe.new").exists());
    }

    #[test]
    fn something_that_is_no_executable_is_not_copied() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("zephyr-mihomo.exe");
        assert!(matches!(
            install_core_copy(b"#!/bin/sh", &dest),
            Err(CopyError::NotAnExecutable)
        ));
        assert!(!dest.exists());
        assert!(!looks_like_executable(b""));
        assert!(looks_like_executable(b"MZ"));
    }

    #[test]
    fn the_hash_is_lower_case_hex_sha256() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }
}
