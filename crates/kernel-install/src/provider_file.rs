//! Read only a regular, single-link provider below a trusted kernel home.
//! Each lookup walks from the trusted home and verifies every component.
use sha2::{Digest as _, Sha256};
use std::{
    fs::File,
    io::{self, Read as _},
    path::Path,
};

const LIMIT: u64 = 32 * 1024 * 1024;

fn invalid() -> io::Error {
    io::ErrorKind::InvalidInput.into()
}

fn components(relative: &str) -> io::Result<Vec<&str>> {
    if relative.len() > 4096 {
        return Err(invalid());
    }
    let mut parts = Vec::new();
    for part in relative.split('/') {
        if parts.len() >= 64
            || part.is_empty()
            || part.ends_with([' ', '.'])
            || part.contains(['\\', ':'])
            || part.chars().any(char::is_control)
        {
            return Err(invalid());
        }
        parts.push(part);
    }
    Ok(parts)
}

#[cfg(unix)]
pub(crate) fn open_below(home: &Path, relative: &str) -> io::Result<File> {
    use rustix::fs::{open, openat, Mode, OFlags};
    let components = components(relative)?;
    let (last, parents) = components.split_last().ok_or_else(invalid)?;
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK;
    let mut directory = open(home, flags | OFlags::DIRECTORY, Mode::empty())?;
    for &name in parents {
        directory = openat(&directory, name, flags | OFlags::DIRECTORY, Mode::empty())?;
    }
    Ok(openat(&directory, *last, flags, Mode::empty())?.into())
}

#[cfg(windows)]
pub(crate) struct HeldPath {
    pub(crate) path: std::path::PathBuf,
    directories: Vec<File>,
}

#[cfg(windows)]
impl HeldPath {
    pub(crate) fn parent(&self) -> io::Result<&File> {
        self.directories.last().ok_or_else(invalid)
    }

    pub(crate) fn confirm(&self) -> io::Result<()> {
        for directory in &self.directories {
            crate::windows::directory_identity(directory)?;
        }
        Ok(())
    }
}

#[cfg(windows)]
pub(crate) fn held_path(home: &Path, relative: &str) -> io::Result<HeldPath> {
    use std::os::windows::fs::OpenOptionsExt as _;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
        FILE_SHARE_READ,
    };
    let components = components(relative)?;
    let (last, parents) = components.split_last().ok_or_else(invalid)?;
    let mut path = home.canonicalize()?;
    // No delete/write sharing on each ancestor until the leaf is open.
    let mut held = Vec::with_capacity(components.len());
    for name in std::iter::once(None).chain(parents.iter().copied().map(Some)) {
        if let Some(part) = name {
            path.push(part);
        }
        let directory = File::options()
            .access_mode(FILE_READ_ATTRIBUTES)
            .share_mode(FILE_SHARE_READ)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&path)?;
        crate::windows::directory_identity(&directory)?;
        held.push(directory);
    }
    Ok(HeldPath {
        path: path.join(last),
        directories: held,
    })
}

#[cfg(windows)]
pub(crate) fn open_below(home: &Path, relative: &str) -> io::Result<File> {
    use std::os::windows::fs::OpenOptionsExt as _;
    use windows_sys::Win32::Storage::FileSystem::{FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ};
    let held = held_path(home, relative)?;
    let file = File::options()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(&held.path)?;
    crate::windows::verify_provider(&file)?;
    held.confirm()?;
    Ok(file)
}

/// The caller supplies the trusted home and its remaining aggregate budget.
/// Errors carry no URL, provider tag, path or file contents.
pub fn read_provider_file(
    home: &Path,
    relative: &str,
    limit: u64,
    active: &dyn Fn() -> bool,
) -> io::Result<Vec<u8>> {
    if !active() {
        return Err(io::ErrorKind::Interrupted.into());
    }
    let mut file = open_below(home, relative)?;
    read_snapshot(&mut file, limit, active)
}

fn read_snapshot(file: &mut File, limit: u64, active: &dyn Fn() -> bool) -> io::Result<Vec<u8>> {
    let before = file.metadata()?;
    if !before.is_file() || before.len() == 0 || before.len() > limit.min(LIMIT) {
        return Err(invalid());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if before.nlink() != 1 {
            return Err(invalid());
        }
    }
    let mut bytes = Vec::new();
    let mut block = [0; 16384];
    loop {
        if !active() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let read = file.read(&mut block)?;
        if read == 0 {
            break;
        }
        if (bytes.len() + read) as u64 > before.len() {
            return Err(invalid());
        }
        bytes.extend_from_slice(block.get(..read).ok_or_else(invalid)?);
    }
    let after = file.metadata()?;
    if bytes.len() as u64 != before.len()
        || after.len() != before.len()
        || after.modified()? != before.modified()?
    {
        return Err(invalid());
    }
    #[cfg(unix)]
    {
        use std::{io::Seek as _, os::unix::fs::MetadataExt as _};
        let changed = |m: &std::fs::Metadata| (m.ctime(), m.ctime_nsec());
        // Replacement can detach this descriptor. Still read the complete
        // old inode, never follow the pathname to its replacement.
        // Some mounted filesystems report nlink=1 and update ctime on
        // replacement. Require stability over the verification pass even
        // when the first pass observed a metadata change.
        if after.nlink() > 1 {
            return Err(invalid());
        }
        // A sync tool can restore mtime, and ctime can be coarse. Compare a
        // second bounded pass on the same descriptor, without a second Vec.
        file.rewind()?;
        for expected in bytes.chunks(block.len()) {
            if !active() {
                return Err(io::ErrorKind::Interrupted.into());
            }
            let part = block.get_mut(..expected.len()).ok_or_else(invalid)?;
            file.read_exact(part)?;
            if part != expected {
                return Err(invalid());
            }
        }
        let final_meta = file.metadata()?;
        if final_meta.len() != before.len()
            || final_meta.modified()? != before.modified()?
            || final_meta.nlink() > 1
            || changed(&after) != changed(&final_meta)
        {
            return Err(invalid());
        }
    }
    if !active() {
        return Err(io::ErrorKind::Interrupted.into());
    }
    Ok(bytes)
}

/// Keep the descriptor alive across the lock wait so an inode or file index
/// cannot be recycled for a different file. The path is always re-resolved
/// beneath the approved home. No file names or digests are exposed to IPC.
pub struct SourceFile {
    held: File,
    relative: String,
    version: Version,
}

impl SourceFile {
    /// Capture the descriptor and bounded bytes together. Plain startup
    /// does not need a separate content digest to identify an atomic save.
    pub fn read(
        home: &Path,
        relative: &str,
        active: &dyn Fn() -> bool,
    ) -> io::Result<(Vec<u8>, Self)> {
        if !active() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let mut held = open_below(home, relative)?;
        let version = Version::read(&held)?;
        let bytes = read_snapshot(&mut held, LIMIT, active)?;
        let source = Self {
            held,
            relative: relative.to_owned(),
            version,
        };
        source.confirm(home)?;
        Ok((bytes, source))
    }

    /// Final metadata fence for the original open file and the live name.
    pub fn confirm(&self, home: &Path) -> io::Result<()> {
        let current = open_below(home, &self.relative)?;
        if Version::read(&current)? != self.version || Version::read(&self.held)? != self.version {
            return Err(invalid());
        }
        Ok(())
    }
}

pub struct ProviderFile {
    source: SourceFile,
    digest: [u8; 32],
}

/// Identity of an editable profile, not a lease on a launch dependency.
/// Sessions and their recovery policies may outlive many atomic saves.
#[derive(PartialEq, Eq)]
pub struct ProfileRevision {
    relative: String,
    version: Version,
    digest: [u8; 32],
}

impl ProfileRevision {
    /// Capture the exact private sibling created by this transaction, then
    /// release its deny-delete handle before the replacement rename.
    pub fn stage(path: &Path, bytes: &[u8]) -> io::Result<Self> {
        let relative = path
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or_else(invalid)?;
        let file = crate::PrivateCandidate::write(path, bytes)?.release()?;
        Ok(Self {
            relative: relative.to_owned(),
            version: Version::read(&file)?,
            digest: Sha256::digest(bytes).into(),
        })
    }

    /// A rename changes the name and Unix ctime, not the object or payload.
    #[must_use]
    pub fn moved_to(&self, published: &Self) -> bool {
        self.version.id == published.version.id
            && self.version.modified == published.version.modified
            && self.version.len == published.version.len
            && self.digest == published.digest
    }

    /// Reopen under the trusted home. The strong handle (including Windows
    /// deny-delete sharing) lives only for the duration of this check.
    pub fn confirm(&self, home: &Path) -> io::Result<()> {
        let held = open_below(home, &self.relative)?;
        let version = Version::read(&held)?;
        if version != self.version {
            return Err(invalid());
        }
        ProviderFile {
            source: SourceFile {
                held,
                version,
                relative: self.relative.clone(),
            },
            digest: self.digest,
        }
        .revalidate(home, &|| true)
    }
}

#[derive(PartialEq, Eq)]
pub(crate) struct Version {
    id: (u64, u64),
    modified: std::time::SystemTime,
    len: u64,
    #[cfg(unix)]
    change: (i64, i64),
}

impl Version {
    pub(crate) fn read(file: &File) -> io::Result<Self> {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt as _;
        let meta = file.metadata()?;
        #[cfg(unix)]
        if meta.nlink() != 1 || meta.ino() == 0 {
            return Err(invalid());
        }
        Ok(Self {
            #[cfg(unix)]
            id: (meta.dev(), meta.ino()),
            #[cfg(windows)]
            id: crate::windows::verify_provider(file)?,
            modified: meta.modified()?,
            len: meta.len(),
            #[cfg(unix)]
            change: (meta.ctime(), meta.ctime_nsec()),
        })
    }
}

impl ProviderFile {
    #[must_use]
    pub fn into_profile_revision(self) -> ProfileRevision {
        ProfileRevision {
            relative: self.source.relative,
            version: self.source.version,
            digest: self.digest,
        }
    }

    /// Keep the original file index live while trading the provider's
    /// deny-delete reservation for a handle that can retire this exact name.
    #[cfg(windows)]
    pub fn retire_private(self, home: &Path) -> io::Result<()> {
        use crate::windows;
        use std::os::windows::fs::OpenOptionsExt as _;
        use windows_sys::Win32::{
            Foundation::GENERIC_READ,
            Storage::FileSystem::{
                DELETE, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE,
                FILE_SHARE_READ,
            },
        };
        let name = self.source.relative.as_str();
        if components(name)?.len() != 1 {
            return Err(invalid());
        }
        self.require_private()?;
        let target = held_path(home, name)?;
        let witness = File::options()
            .access_mode(FILE_READ_ATTRIBUTES)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_DELETE)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&target.path)?;
        if !self.same_file(&witness)? {
            return Err(invalid());
        }
        drop(self.source.held);
        let mut file = File::options()
            .access_mode(GENERIC_READ | DELETE)
            .share_mode(FILE_SHARE_READ)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&target.path)?;
        windows::verify_file(&file)?;
        if Version::read(&file)? != self.source.version
            || <[u8; 32]>::from(Sha256::digest(read_snapshot(&mut file, LIMIT, &|| true)?))
                != self.digest
            || Version::read(&witness)? != self.source.version
        {
            return Err(invalid());
        }
        target.confirm()?;
        windows::verify_file(&file)?;
        windows::dispose(&file)
    }

    /// The caller holds the configuration writer and has proved retirement.
    /// Move first, then check the displaced object before unlinking anything.
    #[cfg(unix)]
    pub(crate) fn retire_private(&self, home: &Path) -> io::Result<()> {
        use rustix::fs::{renameat_with, RenameFlags};
        use std::os::unix::fs::MetadataExt as _;

        let name = self.source.relative.as_str();
        if components(name)?.len() != 1 {
            return Err(invalid());
        }
        self.require_private()?;
        self.revalidate(home, &|| true)?;
        let parent = File::open(home)?;
        let dir = tempfile::Builder::new()
            .prefix(".retired-")
            .tempdir_in(home)?;
        let private = File::open(dir.path())?;
        // No recursive cleanup: if a concurrent edit also claims the original
        // name, preserve both files instead of clobbering either one.
        let path = dir.keep();
        let result = (|| -> io::Result<()> {
            renameat_with(&parent, name, &private, name, RenameFlags::NOREPLACE)?;
            let verified = Self::verify(&path, name, self.digest, &|| true).and_then(|moved| {
                moved.require_private()?;
                let meta = moved.source.held.metadata()?;
                if (meta.dev(), meta.ino()) != self.source.version.id {
                    return Err(invalid());
                }
                moved.source.confirm(&path)
            });
            if let Err(error) = verified {
                renameat_with(&private, name, &parent, name, RenameFlags::NOREPLACE)?;
                return Err(error);
            }
            rustix::fs::unlinkat(&private, name, rustix::fs::AtFlags::empty())?;
            Ok(())
        })();
        let removed = std::fs::remove_dir(path);
        result?;
        removed?;
        parent.sync_all()
    }

    pub(crate) fn same_file(&self, other: &File) -> io::Result<bool> {
        Ok(self.source.version == Version::read(other)?)
    }

    #[cfg(windows)]
    pub(crate) fn require_private(&self) -> io::Result<()> {
        crate::windows::verify_file(&self.source.held)
    }

    #[cfg(unix)]
    pub(crate) fn require_private(&self) -> io::Result<()> {
        use std::os::unix::fs::MetadataExt as _;
        let meta = self.source.held.metadata()?;
        if meta.uid() != rustix::process::geteuid().as_raw() || meta.mode() & 0o7777 != 0o600 {
            return Err(invalid());
        }
        Ok(())
    }

    pub fn verify(
        home: &Path,
        relative: &str,
        digest: [u8; 32],
        active: &dyn Fn() -> bool,
    ) -> io::Result<Self> {
        let (bytes, source) = SourceFile::read(home, relative, active)?;
        if <[u8; 32]>::from(Sha256::digest(&bytes)) != digest {
            return Err(invalid());
        }
        source.confirm(home)?;
        Ok(Self { source, digest })
    }

    /// Timestamp granularity varies across filesystems. Recheck the bounded
    /// content too, so restoring mtime cannot hide an in-place edit.
    pub fn revalidate(&self, home: &Path, active: &dyn Fn() -> bool) -> io::Result<()> {
        if !active() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let mut current = open_below(home, &self.source.relative)?;
        if Version::read(&current)? != self.source.version {
            return Err(invalid());
        }
        let mut hash = Sha256::new();
        let mut remaining = self.source.version.len;
        let mut block = [0; 16384];
        while remaining != 0 {
            if !active() {
                return Err(io::ErrorKind::Interrupted.into());
            }
            let n = current.read(&mut block)?;
            if n == 0 {
                return Err(invalid());
            }
            remaining = remaining.checked_sub(n as u64).ok_or_else(invalid)?;
            hash.update(block.get(..n).ok_or_else(invalid)?);
        }
        if <[u8; 32]>::from(hash.finalize()) != self.digest {
            return Err(invalid());
        }
        self.source.confirm(home)
    }

    /// Final metadata fence after *all* slow checks and the lifecycle lock wait.
    /// The snapshot boundary is the start of this pass. Every observed path
    /// must still designate its original, held version. Subsequent writes are
    /// for the next refresh. Delivery uses only the frozen, checked bytes.
    pub fn confirm_batch(files: &[Self], home: &Path) -> io::Result<()> {
        // Timestamp and inode metadata can have one-second granularity on
        // mounted filesystems. Recheck the bounded content against the digest
        // captured by `verify` so an in-place edit cannot pass the final fence.
        files
            .iter()
            .try_for_each(|file| file.revalidate(home, &|| true))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{cell::Cell, fs};

    #[test]
    fn editable_revision_releases_the_name_but_rejects_replacement() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let home = dir.path();
        let profile = home.join("work.yaml");
        let next = home.join("next");
        fs::write(&profile, b"one")?;
        for (before, after) in [(b"one", b"two"), (b"two", b"two"), (b"two", b"one")] {
            let pinned =
                ProviderFile::verify(home, "work.yaml", Sha256::digest(before).into(), &|| true)?;
            let staged = ProfileRevision::stage(&next, after)?;
            staged.confirm(home)?;
            #[cfg(windows)]
            assert!(fs::rename(&next, &profile).is_err());
            let revision = pinned.into_profile_revision();
            revision.confirm(home)?;
            fs::rename(&next, &profile)?;
            assert!(revision.confirm(home).is_err());
            let actual =
                ProviderFile::verify(home, "work.yaml", Sha256::digest(after).into(), &|| true)?
                    .into_profile_revision();
            assert!(staged.moved_to(&actual));
            assert!(!revision.moved_to(&actual));
        }
        let snapshot =
            ProviderFile::verify(home, "work.yaml", Sha256::digest(b"one").into(), &|| true)?
                .into_profile_revision();
        let modified = fs::metadata(&profile)?.modified()?;
        fs::write(&profile, b"two")?;
        File::options()
            .write(true)
            .open(&profile)?
            .set_modified(modified)?;
        assert!(snapshot.confirm(home).is_err());
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn retire_requires_exclusive_private_delivery() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let home = root.path();
        let name = "run_config.yaml";
        let path = home.join(name);
        let bytes = b"accepted";
        let pin = || ProviderFile::verify(home, name, Sha256::digest(bytes).into(), &|| true);
        crate::write_new_private_file(&path, bytes)?;
        let other = pin()?;
        assert!(pin()?.retire_private(home).is_err());
        assert_eq!(fs::read(&path)?, bytes);
        other.retire_private(home)?;
        assert!(!path.try_exists()?);
        fs::create_dir(home.join("nested"))?;
        let nested = "nested/run_config.yaml";
        crate::write_new_private_file(&home.join(nested), bytes)?;
        let wrong = ProviderFile::verify(home, nested, Sha256::digest(bytes).into(), &|| true)?;
        assert!(wrong.retire_private(home).is_err());
        assert_eq!(fs::read(home.join(nested))?, bytes);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn retire_only_the_pinned_private_delivery() -> io::Result<()> {
        use std::os::unix::fs::PermissionsExt as _;
        let root = tempfile::tempdir()?;
        let name = "run_config.yaml";
        let path = root.path().join(name);
        let pin = || {
            fs::write(&path, b"accepted")?;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
            ProviderFile::verify(
                root.path(),
                name,
                Sha256::digest(b"accepted").into(),
                &|| true,
            )
        };
        let first = pin()?;
        fs::rename(&path, root.path().join("prior"))?;
        let replacement = pin()?;
        assert!(first.retire_private(root.path()).is_err());
        assert_eq!(fs::read(&path)?, b"accepted");
        fs::write(&path, b"new draft")?;
        assert!(replacement.retire_private(root.path()).is_err());
        assert_eq!(fs::read(&path)?, b"new draft");
        pin()?.retire_private(root.path())?;
        assert!(!path.try_exists()?);
        Ok(())
    }

    #[test]
    fn source_read_is_confined_cancellable_and_bound_to_the_original_object() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("profile.yaml");
        fs::write(&path, b"original")?;
        let read = |active| SourceFile::read(root.path(), "profile.yaml", &|| active);
        assert_eq!(
            read(false).err().map(|e| e.kind()),
            Some(io::ErrorKind::Interrupted)
        );
        assert!(SourceFile::read(root.path(), "../profile.yaml", &|| true).is_err());
        let (bytes, source) = read(true)?;
        assert_eq!(bytes, b"original");
        source.confirm(root.path())?;
        #[cfg(unix)]
        {
            fs::rename(&path, root.path().join("old"))?;
            fs::write(&path, b"original")?;
            assert!(source.confirm(root.path()).is_err());
            fs::remove_file(&path)?;
            std::os::unix::fs::symlink("old", &path)?;
            assert!(read(true).is_err());
        }
        Ok(())
    }

    #[test]
    fn verified_versions_recheck_cancellation_and_contents() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("input");
        let bytes = vec![1; 32768];
        fs::write(&path, &bytes)?;
        let digest = Sha256::digest(&bytes).into();
        let version = ProviderFile::verify(root.path(), "input", digest, &|| true)?;
        version.revalidate(root.path(), &|| true)?;
        let calls = Cell::new(0);
        let stop = || {
            calls.set(calls.get() + 1);
            calls.get() < 3
        };
        assert_eq!(
            version
                .revalidate(root.path(), &stop)
                .err()
                .map(|e| e.kind()),
            Some(io::ErrorKind::Interrupted)
        );
        assert_eq!(calls.get(), 3);
        calls.set(0);
        assert_eq!(
            ProviderFile::verify(root.path(), "input", digest, &stop)
                .err()
                .map(|e| e.kind()),
            Some(io::ErrorKind::Interrupted)
        );
        assert_eq!(calls.get(), 3);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn admission_rejects_edits_removal_and_same_content_replacement() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("input");
        for mutation in ["edit", "replace", "delete"] {
            fs::write(&path, b"one")?;
            let version =
                ProviderFile::verify(root.path(), "input", Sha256::digest(b"one").into(), &|| {
                    true
                })?;
            match mutation {
                "edit" => fs::write(&path, b"two")?,
                "replace" => {
                    let next = root.path().join("next");
                    fs::write(&next, b"one")?;
                    fs::rename(&next, &path)?;
                }
                _ => fs::remove_file(&path)?,
            }
            assert!(version.revalidate(root.path(), &|| true).is_err());
        }
        Ok(())
    }

    #[test]
    fn provider_reads_are_confined_bounded_and_cancellable() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let home = root.path().join("home");
        let folder = home.join("nested");
        fs::create_dir_all(&folder)?;
        let source = folder.join("list");
        fs::write(&source, b"test")?;
        let read = |name: &str| read_provider_file(&home, name, 4, &|| true);
        assert_eq!(read("nested/list")?, b"test");
        assert!(read_provider_file(&home, "nested/list", 3, &|| true).is_err());
        for bad in [
            "nested",
            "nested/../nested/list",
            "nested/./list",
            "nested//list",
            "nested/list:alt",
            "nested\\list",
            "/nested/list",
        ] {
            assert!(read(bad).is_err());
        }
        let calls = Cell::new(0);
        assert_eq!(
            read_provider_file(&home, "nested/list", 4, &|| {
                calls.set(calls.get() + 1);
                calls.get() < 3
            })
            .err()
            .map(|e| e.kind()),
            Some(io::ErrorKind::Interrupted)
        );
        fs::hard_link(&source, home.join("second"))?;
        assert!(read("nested/list").is_err());
        assert!(read("second").is_err());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn preserved_mtime_cannot_mix_blocks_but_atomic_replacement_keeps_old_file() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("list");
        let replacement = root.path().join("new");
        let old = [vec![1; 16384], vec![2; 16384]].concat();
        let new = [vec![2; 16384], vec![1; 16384]].concat();
        for atomic in [false, true] {
            fs::write(&path, &old)?;
            let time = fs::metadata(&path)?.modified()?;
            let calls = Cell::new(0);
            let switched = Cell::new(false);
            let overwrite = || -> io::Result<()> {
                if atomic {
                    fs::write(&replacement, &new)?;
                    fs::rename(&replacement, &path)?;
                } else {
                    use std::io::Write as _;
                    let mut file = File::options().write(true).open(&path)?;
                    file.write_all(&new)?;
                    file.set_modified(time)?;
                }
                switched.set(true);
                Ok(())
            };
            let result = read_provider_file(root.path(), "list", LIMIT, &|| {
                calls.set(calls.get() + 1);
                calls.get() != 3 || overwrite().is_ok()
            });
            assert!(switched.get());
            if atomic {
                assert_eq!(result?, old);
            } else {
                assert_eq!(
                    result.err().map(|e| e.kind()),
                    Some(io::ErrorKind::InvalidInput)
                );
            }
            assert_eq!(
                read_provider_file(root.path(), "list", LIMIT, &|| true)?,
                new
            );
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn neither_a_directory_link_nor_a_leaf_link_can_escape() -> io::Result<()> {
        use std::os::unix::fs::symlink;
        let root = tempfile::tempdir()?;
        let home = root.path().join("home");
        fs::create_dir(&home)?;
        fs::write(root.path().join("list"), b"secret")?;
        symlink(root.path(), home.join("dir"))?;
        symlink(root.path().join("list"), home.join("leaf"))?;
        for name in ["dir/list", "leaf"] {
            assert!(read_provider_file(&home, name, 100, &|| true).is_err());
        }
        Ok(())
    }
}
