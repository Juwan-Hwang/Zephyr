//! Read only a regular, single-link provider below a trusted kernel home.
//! Never reopen the user-controlled relative path after verification.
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
fn open_below(home: &Path, relative: &str) -> io::Result<File> {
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
fn open_below(home: &Path, relative: &str) -> io::Result<File> {
    use std::os::windows::fs::{MetadataExt as _, OpenOptionsExt as _};
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
        FILE_READ_ATTRIBUTES, FILE_SHARE_READ,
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
        let meta = directory.metadata()?;
        if !meta.is_dir() || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(invalid());
        }
        held.push(directory);
    }
    let file = File::options()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path.join(last))?;
    crate::windows::verify_provider(&file)?;
    for parent in &held {
        if parent.metadata()?.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(invalid());
        }
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::{cell::Cell, fs};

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
