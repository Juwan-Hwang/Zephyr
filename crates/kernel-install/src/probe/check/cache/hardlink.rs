//! Windows accounts do not need developer mode to create a same-volume hard
//! link. The permanent name always exists. Before adding a second name, sync
//! its location so a crash can leave at most one identifiable stale link.
use crate::{
    invalid,
    private::{create_or_open, identity, open_private},
};
use std::{
    fs::{self, File},
    io::{self, Read as _, Write as _},
    path::Path,
};

#[cfg(windows)]
use crate::windows::cache_identity;

#[cfg(unix)]
fn cache_identity(file: &File) -> io::Result<(u64, u64)> {
    use std::os::unix::fs::MetadataExt as _;
    let meta = file.metadata()?;
    if !meta.is_file()
        || meta.nlink() != 2
        || meta.mode() & 0o7777 != 0o600
        || meta.uid() != rustix::process::geteuid().as_raw()
    {
        return Err(invalid());
    }
    identity(file)
}

fn linked_file(path: &Path, recovering: bool) -> io::Result<File> {
    let mut options = File::options();
    options.read(true).write(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ, FILE_SHARE_WRITE,
        };
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
        if !recovering {
            options.share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE);
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        let _ = recovering;
        options.custom_flags(rustix::fs::OFlags::NOFOLLOW.bits().cast_signed());
    }
    let file = options.open(path)?;
    cache_identity(&file)?;
    Ok(file)
}

pub(super) fn verify(file: &File, path: &Path, link: &Path) -> io::Result<()> {
    let expected = cache_identity(file)?;
    for name in [path, link] {
        if cache_identity(&linked_file(name, false)?)? != expected {
            return Err(invalid());
        }
    }
    Ok(())
}

fn pair(path: &Path, link: &Path, expected: (u64, u64)) -> io::Result<File> {
    fs::hard_link(path, link)?;
    let file = linked_file(path, false)?;
    if cache_identity(&file)? != expected {
        return Err(invalid());
    }
    verify(&file, path, link)?;
    Ok(file)
}

// Both files are empty, in this candidate only. Never create, touch, lock or
// inspect the live database while issuing or rechecking a preflight receipt.
pub(in super::super) fn probe(work: &Path, name: &str) -> io::Result<()> {
    let path = work.join(".cache-probe");
    let link = work.join(name);
    crate::write_new_private_file(&path, &[])?;
    let expected = identity(&open_private(&path)?)?;
    drop(pair(&path, &link, expected)?);
    fs::remove_file(link)?;
    fs::remove_file(path)
}

fn candidate(name: &str) -> io::Result<&str> {
    if !name.strip_prefix(".candidate-").is_some_and(|suffix| {
        (1..=64).contains(&suffix.len())
            && suffix
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    }) {
        return Err(invalid());
    }
    Ok(name)
}

fn recorded_link(
    home: &Path,
    path: &Path,
    record: &Path,
    expected: (u64, u64),
) -> io::Result<std::path::PathBuf> {
    let mut text = String::new();
    open_private(record)?.take(129).read_to_string(&mut text)?;
    let (key, leaf) = text.split_once('/').ok_or_else(invalid)?;
    if key != format!("{:016x}{:016x}", expected.0, expected.1) {
        return Err(invalid());
    }
    let outer = home.join(candidate(leaf)?);
    let work = outer.join("private");
    if !outer.symlink_metadata()?.is_dir()
        || !work.symlink_metadata()?.is_dir()
        || work.canonicalize()? != work
    {
        return Err(invalid());
    }
    let link = work.join(path.file_name().ok_or_else(invalid)?);
    Ok(link)
}

// A running child legitimately holds a second name. Allow delete sharing
// while observing it so retirement can remove the candidate directory.
pub(super) fn inspect(path: &Path) -> io::Result<(File, (u64, u64))> {
    let database = linked_file(path, true)?;
    let id = cache_identity(&database)?;
    let home = path.parent().and_then(Path::parent).ok_or_else(invalid)?;
    let link = recorded_link(home, path, &path.with_extension("location"), id)?;
    if cache_identity(&linked_file(&link, true)?)? != id {
        return Err(invalid());
    }
    Ok((database, id))
}

fn recover(home: &Path, path: &Path, record: &Path) -> io::Result<File> {
    let database = linked_file(path, true)?;
    database.try_lock()?;
    let expected = cache_identity(&database)?;
    let link = recorded_link(home, path, record, expected)?;
    #[cfg(windows)]
    crate::windows::remove_cache_link(&link, expected)?;
    #[cfg(unix)]
    {
        if cache_identity(&linked_file(&link, false)?)? != expected {
            return Err(invalid());
        }
        fs::remove_file(link)?;
    }
    database.unlock()?;
    drop(database);
    let restored = open_private(path)?;
    if identity(&restored)? != expected {
        return Err(invalid());
    }
    Ok(restored)
}

// Called only while holding the exclusive profile lease. A single name is
// authoritative even if a previous writer crashed while syncing the record.
pub(super) fn attach(path: &Path, link: &Path) -> io::Result<File> {
    let home = path.parent().and_then(Path::parent).ok_or_else(invalid)?;
    let work = link.parent().ok_or_else(invalid)?;
    let outer = work.parent().ok_or_else(invalid)?;
    let leaf = candidate(
        outer
            .file_name()
            .and_then(|v| v.to_str())
            .ok_or_else(invalid)?,
    )?;
    if work != home.join(leaf).join("private")
        || work.canonicalize()? != work
        || link.file_name() != path.file_name()
    {
        return Err(invalid());
    }
    let record = path.with_extension("location");
    let database = create_or_open(path).or_else(|_error| recover(home, path, &record))?;
    database.try_lock()?;
    let expected = identity(&database)?;
    let mut receipt = create_or_open(&record)?;
    receipt.set_len(0)?;
    write!(receipt, "{:016x}{:016x}/{leaf}", expected.0, expected.1)?;
    receipt.sync_all()?;
    database.unlock()?;
    drop(database);
    pair(path, link, expected)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::probe::check::Workspace;

    #[test]
    fn candidate_probe_and_interrupted_handoff_keep_the_permanent_name() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let home = root.path().canonicalize()?;
        let current = Workspace::new(&home)?;
        let next = Workspace::new(&home)?;
        #[cfg(unix)]
        let work =
            |workspace: &Workspace| crate::private::private_directory(workspace.path(), "private");
        #[cfg(windows)]
        let work = |workspace: &Workspace| Ok::<_, io::Error>(workspace.path().to_owned());
        let a = work(&current)?;
        let b = work(&next)?;
        let name = "fixture.db";
        probe(&a, name)?;
        assert!(!home.join(".fake-ip").exists());
        #[cfg(unix)]
        let dir = crate::private::private_directory(&home, ".fake-ip")?;
        #[cfg(windows)]
        let private = crate::windows::PrivateDirectory::persistent(&home, ".fake-ip")?;
        #[cfg(windows)]
        let dir = private.path();
        let path = dir.join(name);
        let first = a.join(name);
        let second = b.join(name);
        crate::write_new_private_file(&path, b"addresses")?;
        let file = attach(&path, &first)?;
        file.try_lock()?;
        let (observed, id) = inspect(&path)?;
        assert_eq!(id, cache_identity(&file)?);
        drop(observed);
        probe(&b, name)?;
        assert!(attach(&path, &second).is_err());
        verify(&file, &path, &first)?;
        file.unlock()?; // forked test workers can still hold a duplicate until exec
        drop(file); // simulated owner death before TempDir cleanup
        let record = path.with_extension("location");
        let location = fs::read(&record)?;
        fs::write(&record, b"invalid/../../other")?;
        assert!(inspect(&path).is_err());
        assert!(attach(&path, &second).is_err());
        assert_eq!(fs::read(&first)?, b"addresses");
        fs::write(&record, location)?;
        let result = attach(&path, &second);
        assert!(!first.exists());
        // Some Unix test mounts retain an extra hard link in a trash
        // directory after unlink. Such a file must never be reattached.
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt as _;
            if !second.exists() && path.metadata()?.nlink() > 1 {
                assert!(result.is_err());
                assert!(open_private(&path).is_err());
                assert_eq!(fs::read(&path)?, b"addresses");
                return Ok(());
            }
        }
        let recovered = result?;
        verify(&recovered, &path, &second)?;
        assert_eq!(fs::read(&second)?, b"addresses");
        drop(recovered);
        drop(next);
        assert_eq!(fs::read(&path)?, b"addresses");
        open_private(&path)?;
        Ok(())
    }

    #[test]
    fn failed_probe_cannot_overwrite_a_candidate_or_attach_a_foreign_alias() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let work = Workspace::new(root.path())?;
        let path = work.path().join("occupied");
        crate::write_new_private_file(&path, b"untouched")?;
        assert!(probe(work.path(), "occupied").is_err());
        assert_eq!(fs::read(path)?, b"untouched");
        for untrusted in [
            ".candidate-../x",
            ".candidate-",
            ".candidate-a:b",
            "private",
        ] {
            assert!(candidate(untrusted).is_err());
        }
        Ok(())
    }
}
