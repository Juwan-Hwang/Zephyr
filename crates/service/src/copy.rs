//! Keeping the service's copy of the core in step with the app's.
//!
//! The service never runs the core from the app's directory: it copies
//! `zephyr-mihomo.exe` into its own directory and runs the copy. The app's
//! file is then never locked by a running core, so the app (or its core
//! updater) can replace it at any time; the next start copies it again when
//! it changed.

use sha2::{Digest as _, Sha256};
use std::io::{Read as _, Write as _};
use std::path::Path;

/// Largest core accepted. The core is a few tens of megabytes.
pub const MAX_CORE_BYTES: u64 = 256 * 1024 * 1024;

/// Why a core could not be taken.
#[derive(Debug)]
pub enum CopyError {
    /// The source is not a Windows executable (no `MZ` header) or is too big.
    NotAnExecutable,
    /// The source is not the file the app asked for: its SHA-256 differs from
    /// the one in the request (the core was replaced after the app hashed it).
    HashMismatch {
        /// What the app hashed, in lower-case hex.
        expected: String,
        /// What the service read, in lower-case hex.
        actual: String,
    },
    /// Writing the copy failed.
    Io(std::io::Error),
}

impl std::fmt::Display for CopyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotAnExecutable => write!(f, "the core is not a Windows executable"),
            Self::HashMismatch { expected, actual } => write!(
                f,
                "the core changed after the app checked it (expected sha256 {expected}, read {actual})"
            ),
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

/// Whether `value` is a SHA-256 in hex (64 hex digits, either case).
#[must_use]
pub fn is_sha256_hex(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Whether two SHA-256 hex strings name the same digest (case aside).
#[must_use]
pub fn same_sha256(a: &str, b: &str) -> bool {
    is_sha256_hex(a) && a.eq_ignore_ascii_case(b)
}

/// SHA-256 of the file at `path`, in lower-case hex, read in chunks (the core
/// is tens of megabytes; at most one byte past [`MAX_CORE_BYTES`] is read, to
/// tell an oversized file from one at the limit).
///
/// # Errors
/// When the file cannot be read, or is larger than [`MAX_CORE_BYTES`].
pub fn sha256_file_hex(path: &Path) -> std::io::Result<String> {
    let file = std::fs::File::open(path)?;
    let mut reader = file.take(MAX_CORE_BYTES + 1);
    let mut hasher = Sha256::new();
    let mut buffer = vec![0_u8; 256 * 1024];
    let mut total = 0_u64;
    loop {
        let read = reader.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        total += u64::try_from(read).unwrap_or(u64::MAX);
        if total > MAX_CORE_BYTES {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "the core is larger than the service accepts",
            ));
        }
        hasher.update(buffer.get(..read).unwrap_or_default());
    }
    Ok(hex::encode(hasher.finalize()))
}

/// A core read once and hashed once: what [`verify_core`] checked is exactly
/// what [`install_core_copy`] writes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedCore {
    bytes: Vec<u8>,
    sha256: String,
}

impl VerifiedCore {
    /// SHA-256 of the core, in lower-case hex.
    #[must_use]
    pub fn sha256(&self) -> &str {
        &self.sha256
    }
}

/// Check the core's bytes before anything acts on them: an executable and,
/// when the app sent one, with the SHA-256 the app computed of the file it
/// meant to run. Runs before the service stops the running core, so a core
/// that changed meanwhile leaves the running one alone.
///
/// # Errors
/// [`CopyError::NotAnExecutable`] for bytes that are no executable,
/// [`CopyError::HashMismatch`] when they are not what the app hashed.
pub fn verify_core(
    source: Vec<u8>,
    expected_sha256: Option<&str>,
) -> Result<VerifiedCore, CopyError> {
    if !looks_like_executable(&source) {
        return Err(CopyError::NotAnExecutable);
    }
    let sha256 = sha256_hex(&source);
    if let Some(expected) = expected_sha256 {
        if !same_sha256(expected, &sha256) {
            return Err(CopyError::HashMismatch {
                expected: expected.to_ascii_lowercase(),
                actual: sha256,
            });
        }
    }
    Ok(VerifiedCore {
        bytes: source,
        sha256,
    })
}

/// Put `core` (see [`verify_core`]) at `dest`, unless the file there already
/// has the same content. The new file is written next to `dest` and renamed
/// over it, so a failed copy never leaves a half-written core behind.
///
/// # Errors
/// [`CopyError::Io`] when the copy could not be written.
pub fn install_core_copy(core: &VerifiedCore, dest: &Path) -> Result<CoreCopy, CopyError> {
    let sha256 = core.sha256.clone();
    let source = core.bytes.as_slice();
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
    use super::{
        install_core_copy, is_sha256_hex, looks_like_executable, same_sha256, sha256_file_hex,
        sha256_hex, verify_core, CopyError, VerifiedCore,
    };

    fn verified(bytes: &[u8]) -> VerifiedCore {
        verify_core(bytes.to_vec(), None).unwrap()
    }

    #[test]
    fn the_copy_is_written_once_and_again_when_the_source_changes() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir
            .path()
            .join("core")
            .join("S-1-5-18")
            .join("zephyr-mihomo.exe");

        let first = install_core_copy(&verified(b"MZ one"), &dest).unwrap();
        assert!(first.copied);
        assert_eq!(first.sha256, sha256_hex(b"MZ one"));
        assert_eq!(std::fs::read(&dest).unwrap(), b"MZ one");

        let same = install_core_copy(&verified(b"MZ one"), &dest).unwrap();
        assert!(!same.copied);

        let changed = install_core_copy(&verified(b"MZ two"), &dest).unwrap();
        assert!(changed.copied);
        assert_eq!(std::fs::read(&dest).unwrap(), b"MZ two");
        assert!(!dest.with_extension("exe.new").exists());
    }

    #[test]
    fn something_that_is_no_executable_is_not_copied() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("zephyr-mihomo.exe");
        assert!(matches!(
            verify_core(b"#!/bin/sh".to_vec(), None),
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

    #[test]
    fn the_core_the_app_hashed_passes_in_either_case() {
        let expected = sha256_hex(b"MZ core");
        let core = verify_core(b"MZ core".to_vec(), Some(&expected)).unwrap();
        assert_eq!(core.sha256(), expected);
        let upper = expected.to_ascii_uppercase();
        assert!(verify_core(b"MZ core".to_vec(), Some(&upper)).is_ok());
        // No expectation (an app that sends none): only the executable check.
        assert!(verify_core(b"MZ core".to_vec(), None).is_ok());
    }

    #[test]
    fn a_core_replaced_after_the_app_hashed_it_is_refused_and_not_copied() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("zephyr-mihomo.exe");
        install_core_copy(&verified(b"MZ running"), &dest).unwrap();
        let expected = sha256_hex(b"MZ what the app meant");
        let refused = verify_core(b"MZ swapped in".to_vec(), Some(&expected));
        let Err(CopyError::HashMismatch {
            expected: wanted,
            actual,
        }) = refused
        else {
            unreachable!("expected a mismatch, got {refused:?}");
        };
        assert_eq!(wanted, expected);
        assert_eq!(actual, sha256_hex(b"MZ swapped in"));
        // Nothing was written: the copy in place is the one that ran before.
        assert_eq!(std::fs::read(&dest).unwrap(), b"MZ running");
        // A malformed expectation never matches.
        assert!(matches!(
            verify_core(b"MZ x".to_vec(), Some("not-a-hash")),
            Err(CopyError::HashMismatch { .. })
        ));
    }

    #[test]
    fn sha256_strings_compare_only_when_well_formed() {
        let hash = sha256_hex(b"abc");
        assert!(is_sha256_hex(&hash));
        assert!(is_sha256_hex(&hash.to_ascii_uppercase()));
        assert!(!is_sha256_hex(&hash[..63]));
        assert!(!is_sha256_hex(&format!("{}g", &hash[..63])));
        assert!(same_sha256(&hash.to_ascii_uppercase(), &hash));
        assert!(!same_sha256("", ""));
        assert!(!same_sha256(&hash, &sha256_hex(b"abd")));
    }

    #[test]
    fn a_file_hashes_like_its_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("zephyr-mihomo.exe");
        // Larger than one read chunk, so the chunks are joined right.
        let bytes: Vec<u8> = (0..600_000_u32).map(|i| (i % 251) as u8).collect();
        std::fs::write(&path, &bytes).unwrap();
        assert_eq!(sha256_file_hex(&path).unwrap(), sha256_hex(&bytes));
        assert!(sha256_file_hex(&dir.path().join("missing.exe")).is_err());
    }
}
