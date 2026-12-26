//! Independent, append-only allocation receipts. A missing database must
//! never look like the first launch, even after the cache directory is lost.
use super::{guard, Pool};
use crate::{invalid, private::open_private};
use std::{
    io::{self, Read as _},
    path::Path,
};

const HISTORY: &str = ".fake-ip-history";

// Older builds allocated in the per-kernel directory. Reserve those ranges
// even for the same profile. The new root cannot prove it would use the
// same live database, and must never copy or recreate it.
fn prior_layout(home: &Path, pool: Pool) -> io::Result<()> {
    let previous = home.join(zephyr_kernel::KernelKind::SingBox.id());
    match previous.symlink_metadata() {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Ok(meta) if meta.is_dir() => {}
        _ => return Err(invalid()),
    }
    for dir in [previous.join(HISTORY), previous.join(".fake-ip")] {
        if guard::private_directory_exists(&dir)? {
            pool.check(&dir, None)?;
        }
    }
    Ok(())
}

pub(super) fn bundled(home: &Path, pool: Pool, bytes: [u8; 5]) -> io::Result<()> {
    prior_layout(home, pool)?;
    #[cfg(unix)]
    let dir = &crate::private::private_directory(home, HISTORY)?;
    #[cfg(windows)]
    let protected = crate::windows::PrivateDirectory::persistent(home, HISTORY)?;
    #[cfg(windows)]
    let dir = protected.path();
    let marker = format!("bundled-{}", hex::encode(bytes));
    pool.check(dir, Some(&marker))?;
    let file = crate::private::create_or_open(&dir.join(marker))?;
    if file.metadata()?.len() != 0 {
        return Err(invalid());
    }
    Ok(())
}

fn fingerprint(path: &Path) -> io::Result<[u8; 32]> {
    let (file, (volume, object)) = guard::database(path)?;
    // Include birth time on filesystems that expose it. The inode alone
    // can be recycled once all handles have been closed.
    let born = file
        .metadata()?
        .created()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos());
    let mut bytes = [0; 32];
    bytes[..8].copy_from_slice(&volume.to_be_bytes());
    bytes[8..16].copy_from_slice(&object.to_be_bytes());
    bytes[16..].copy_from_slice(&born.to_be_bytes());
    Ok(bytes)
}

pub(super) fn verify(home: &Path, name: &str) -> io::Result<()> {
    let mut record = open_private(&home.join(HISTORY).join(name))?;
    let mut bytes = [0; 32];
    if record.metadata()?.len() != 32 {
        return Err(invalid());
    }
    record.read_exact(&mut bytes)?;
    if fingerprint(&home.join(".fake-ip").join(name))? != bytes {
        return Err(invalid());
    }
    Ok(())
}

pub(super) fn check(home: &Path, pool: Pool, reuse: Option<&str>) -> io::Result<()> {
    prior_layout(home, pool)?;
    let history = home.join(HISTORY);
    if guard::private_directory_exists(&history)? {
        pool.check(&history, reuse)?;
    }
    if let Some(name) = reuse {
        let record = history.join(name);
        let database = home.join(".fake-ip").join(name);
        // Neither half can bootstrap a new history on its own.
        if record.try_exists()? || database.try_exists()? {
            verify(home, name)?;
        }
    }
    Ok(())
}

// The allocation lock is held. Sync the receipt before the core can open
// the database. Never overwrite a pre-existing identity during a retry.
pub(super) fn bind(home: &Path, name: &str) -> io::Result<()> {
    #[cfg(unix)]
    let dir = &crate::private::private_directory(home, HISTORY)?;
    #[cfg(windows)]
    let protected = crate::windows::PrivateDirectory::persistent(home, HISTORY)?;
    #[cfg(windows)]
    let dir = protected.path();
    let path = dir.join(name);
    if !path.try_exists()? {
        let bytes = fingerprint(&home.join(".fake-ip").join(name))?;
        crate::write_new_private_file(&path, &bytes)?;
        #[cfg(unix)]
        std::fs::File::open(dir)?.sync_all()?;
    }
    verify(home, name)
}
