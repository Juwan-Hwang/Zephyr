//! The native picker passes an explicit selection. In particular, a path from
//! inside a document can never cause a sibling file to be opened automatically.
mod image;
use crate::{check_native_privileges, CheckedConfig, VerifiedBuild};
pub use image::NativeImage;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    io::{self, Read as _},
    path::{Path, PathBuf},
};
use zephyr_kernel::{NativeConfig, NativeEffects, NativeIssue};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttachmentError {
    Privilege,
    Selection,
    Read,
    Document(NativeIssue),
    Probe,
    Check,
}

/// Neither serializable nor printable. Keep the selected snapshot, never a
/// pathname that might refer to a different file at preflight time.
pub struct NativeAttachment {
    source: Vec<u8>,
    files: BTreeMap<String, Vec<u8>>,
}

/// Freeze the document before asking for any additional files. It must not
/// be possible to switch the requested resources under an open dialog.
pub struct NativeSource {
    bytes: Vec<u8>,
    effects: NativeEffects,
    required: BTreeSet<String>,
}

impl NativeSource {
    pub fn select(source: &Path) -> Result<Self, AttachmentError> {
        check_native_privileges().map_err(|_error| AttachmentError::Privilege)?;
        Self::read(source)
    }

    fn read(source: &Path) -> Result<Self, AttachmentError> {
        let bytes = read_regular(source, 16 * 1024 * 1024)?;
        let view = NativeConfig::inspect(&bytes).map_err(AttachmentError::Document)?;
        let (effects, required) = view.into_selection();
        if required.len() > crate::probe::MAX_DEPENDENCIES {
            return Err(AttachmentError::Selection);
        }
        Ok(Self {
            bytes,
            effects,
            required,
        })
    }

    #[must_use]
    pub fn dependency_count(&self) -> usize {
        self.required.len()
    }

    pub fn attach(
        self,
        files: &[PathBuf],
    ) -> Result<(NativeAttachment, NativeEffects), AttachmentError> {
        check_native_privileges().map_err(|_error| AttachmentError::Privilege)?;
        self.read_files(files)
    }

    fn read_files(
        self,
        files: &[PathBuf],
    ) -> Result<(NativeAttachment, NativeEffects), AttachmentError> {
        if files.len() != self.required.len() {
            return Err(AttachmentError::Selection);
        }
        let mut approved = BTreeMap::new();
        for path in files {
            let name = path
                .file_name()
                .and_then(|name| name.to_str())
                .filter(|name| self.required.contains(*name))
                .ok_or(AttachmentError::Selection)?;
            if approved.insert(name, path).is_some() {
                return Err(AttachmentError::Selection);
            }
        }
        let mut remaining = crate::probe::MAX_TOTAL;
        let mut snapshots = BTreeMap::new();
        for (name, path) in approved {
            let content = read_regular(path, remaining)?;
            remaining -= content.len() as u64;
            snapshots.insert(name.to_owned(), content);
        }
        Ok((
            NativeAttachment {
                source: self.bytes,
                files: snapshots,
            },
            self.effects,
        ))
    }
}

impl NativeAttachment {
    pub fn inspect(&self) -> Result<NativeConfig<'_>, AttachmentError> {
        NativeConfig::inspect(&self.source).map_err(AttachmentError::Document)
    }

    /// Only after the user has seen the side effects and approved this exact
    /// snapshot. No network or automatic acquisition of privileges here.
    pub fn check(
        &self,
        build: VerifiedBuild,
        active: &dyn Fn() -> bool,
    ) -> Result<CheckedConfig, AttachmentError> {
        check_native_privileges().map_err(|_error| AttachmentError::Privilege)?;
        let view = self.inspect()?;
        if view.kind() != build.identity().kind {
            return Err(AttachmentError::Selection);
        }
        let files = self
            .files
            .iter()
            .map(|(name, content)| (name.clone(), content.as_slice()))
            .collect();
        build
            .probe_native_if(active)
            .map_err(|error| {
                if error.kind() == io::ErrorKind::PermissionDenied {
                    AttachmentError::Privilege
                } else {
                    AttachmentError::Probe
                }
            })?
            .check_native(&view, &files, active)
            .map_err(|_error| AttachmentError::Check)
    }
}

fn read_regular(path: &Path, limit: u64) -> Result<Vec<u8>, AttachmentError> {
    let metadata = path
        .symlink_metadata()
        .map_err(|_error| AttachmentError::Read)?;
    if !metadata.is_file() || metadata.len() == 0 || metadata.len() > limit {
        return Err(AttachmentError::Selection);
    }
    let file = open_source(path).map_err(|_error| AttachmentError::Read)?;
    let meta = file.metadata().map_err(|_error| AttachmentError::Read)?;
    if !meta.is_file() || meta.len() != metadata.len() {
        return Err(AttachmentError::Selection);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if meta.dev() != metadata.dev() || meta.ino() != metadata.ino() {
            return Err(AttachmentError::Selection);
        }
    }
    let mut result = Vec::new();
    file.take(meta.len() + 1)
        .read_to_end(&mut result)
        .map_err(|_error| AttachmentError::Read)?;
    if result.len() as u64 != meta.len() {
        return Err(AttachmentError::Read);
    }
    Ok(result)
}

#[cfg(unix)]
fn open_source(path: &Path) -> io::Result<File> {
    use rustix::fs::{open, Mode, OFlags};
    Ok(open(
        path,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )?
    .into())
}

#[cfg(windows)]
fn open_source(path: &Path) -> io::Result<File> {
    use std::os::windows::fs::{MetadataExt as _, OpenOptionsExt as _};
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT,
    };
    if path
        .file_name()
        .is_none_or(|name| name.as_encoded_bytes().contains(&b':'))
    {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let file = File::options()
        .read(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    if file.metadata()?.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selection_is_exact_explicit_and_frozen() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("profile.jsonc");
        let asset = root.path().join("local.srs");
        let source = br#"{// keep this
            "route":{"rule_set":[{"type":"local","path":"local.srs"}]},
        }"#;
        std::fs::write(&path, source)?;
        std::fs::write(&asset, b"fixture")?;
        assert_eq!(
            NativeSource::read(&path)
                .and_then(|draft| draft.read_files(&[]))
                .err(),
            Some(AttachmentError::Selection)
        );
        assert_eq!(
            NativeSource::read(&path)
                .and_then(|draft| draft.read_files(&[root.path().join("other.srs")]))
                .err(),
            Some(AttachmentError::Selection)
        );
        let draft = NativeSource::read(&path).map_err(|_err| io::Error::other("document"))?;
        assert_eq!(draft.dependency_count(), 1);
        std::fs::write(&path, b"{}")?;
        let (snapshot, effects) = draft
            .read_files(std::slice::from_ref(&asset))
            .map_err(|_err| io::Error::other("selection"))?;
        assert_eq!(effects.local_rule_sets, 1);
        std::fs::write(&asset, b"replacement")?;
        assert_eq!(snapshot.source, source);
        assert_eq!(
            snapshot.files.get("local.srs").map(Vec::as_slice),
            Some(b"fixture".as_slice())
        );
        assert!(read_regular(&asset, 3).is_err());
        assert!(read_regular(root.path(), 10_000).is_err());
        #[cfg(unix)]
        {
            let link = root.path().join("link.json");
            std::os::unix::fs::symlink(&path, &link)?;
            assert!(read_regular(&link, 10_000).is_err());
        }
        Ok(())
    }
}
