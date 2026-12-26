//! Independent allocation receipts with durable checkpoints. A missing database must
//! never look like the first launch, even after the cache directory is lost.
pub(super) mod bundled;
use super::{guard, Pool};
use crate::{invalid, private::open_private};
use sha2::{Digest as _, Sha256};
use std::{
    fs::File,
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

fn fingerprint(file: &File, (volume, object): (u64, u64)) -> io::Result<[u8; 32]> {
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

// Fresh is the only state in which an empty database is admissible. Active
// is durable *before* spawn. If the host disappears or the child is killed,
// no subsequent process may treat the last offline digest as current.
const FRESH: u8 = 1;
const ACTIVE: u8 = 2;
const SEALED: u8 = 3;

#[derive(Clone, Copy, PartialEq, Eq)]
struct Receipt {
    identity: [u8; 32],
    state: u8,
    digest: [u8; 32],
}

impl Receipt {
    fn encode(self) -> Vec<u8> {
        let mut data = self.identity.to_vec();
        data.push(self.state);
        data.extend_from_slice(&self.digest);
        data
    }

    fn read(path: &Path) -> io::Result<Self> {
        let mut record = open_private(path)?;
        if record.metadata()?.len() != 65 {
            // Older identity-only receipts cannot prove content continuity.
            return Err(invalid());
        }
        let mut identity = [0; 32];
        let mut state = [0];
        let mut digest = [0; 32];
        record.read_exact(&mut identity)?;
        record.read_exact(&mut state)?;
        record.read_exact(&mut digest)?;
        Ok(Self {
            identity,
            state: state[0],
            digest,
        })
    }

    fn replace(self, path: &Path, next: Self) -> io::Result<()> {
        let dir = path.parent().ok_or_else(invalid)?;
        let pending = path.with_extension("pending");
        // A failed sync leaves the previous state authoritative. Never
        // promote an abandoned temporary file on the next open.
        if pending.try_exists()? {
            drop(open_private(&pending)?);
            std::fs::remove_file(&pending)?;
        }
        crate::write_new_private_file(&pending, &next.encode())?;
        if Self::read(path)? != self {
            return Err(invalid());
        }
        #[cfg(unix)]
        {
            std::fs::rename(pending, path)?;
            File::open(dir)?.sync_all()?;
        }
        #[cfg(windows)]
        {
            let _ = dir;
            crate::windows::replace_synced(&pending, path)?;
        }
        Ok(())
    }
}

fn digest(file: &File) -> io::Result<[u8; 32]> {
    // Always use a freshly opened handle, never the core's file offset.
    let len = file.metadata()?.len();
    let mut input = file.take(len);
    let mut hash = Sha256::new();
    let mut buf = [0; 8192];
    loop {
        let n = input.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hash.update(buf.get(..n).ok_or_else(invalid)?);
    }
    if input.limit() != 0 || file.metadata()?.len() != len {
        return Err(invalid());
    }
    Ok(hash.finalize().into())
}

fn read(home: &Path, name: &str) -> io::Result<(Receipt, File)> {
    let receipt = Receipt::read(&home.join(HISTORY).join(name))?;
    let (file, id) = guard::database(&home.join(".fake-ip").join(name))?;
    if fingerprint(&file, id)? != receipt.identity {
        return Err(invalid());
    }
    Ok((receipt, file))
}

fn offline(home: &Path, name: &str) -> io::Result<Receipt> {
    let (receipt, file) = read(home, name)?;
    if !matches!(receipt.state, FRESH | SEALED)
        || (receipt.state == FRESH) != (file.metadata()?.len() == 0)
        || digest(&file)? != receipt.digest
    {
        return Err(invalid());
    }
    Ok(receipt)
}

pub(super) fn verify(home: &Path, name: &str) -> io::Result<()> {
    let (receipt, file) = read(home, name)?;
    if receipt.state != ACTIVE {
        return offline(home, name).map(|_| ());
    }
    // Only preflight and live checks may observe a changing database. A
    // fresh attachment always needs offline proof, even when it holds a lock.
    let (hash, _) = Pool::parse(name)?;
    let writer = open_private(&home.join(".fake-ip").join(format!("{hash}.lock")))?;
    if file.metadata()?.len() == 0
        || !matches!(writer.try_lock(), Err(std::fs::TryLockError::WouldBlock))
    {
        return Err(invalid());
    }
    Ok(())
}

pub(super) fn spawn<T>(
    home: &Path,
    name: &str,
    create: impl FnOnce() -> io::Result<T>,
) -> io::Result<T> {
    let before = offline(home, name)?;
    let path = home.join(HISTORY).join(name);
    let active = Receipt {
        state: ACTIVE,
        ..before
    };
    before.replace(&path, active)?;
    match create() {
        Ok(child) => Ok(child),
        Err(error) => {
            active.replace(&path, before)?;
            Err(error)
        }
    }
}

pub(super) fn finish(home: &Path, name: &str) -> io::Result<()> {
    let (active, file) = read(home, name)?;
    if active.state != ACTIVE || file.metadata()?.len() == 0 {
        return Err(invalid());
    }
    file.sync_all()?;
    let sealed = Receipt {
        state: SEALED,
        digest: digest(&file)?,
        ..active
    };
    active.replace(&home.join(HISTORY).join(name), sealed)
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
        let (file, id) = guard::database(&home.join(".fake-ip").join(name))?;
        if file.metadata()?.len() != 0 {
            return Err(invalid());
        }
        let fresh = Receipt {
            identity: fingerprint(&file, id)?,
            state: FRESH,
            digest: digest(&file)?,
        };
        crate::write_new_private_file(&path, &fresh.encode())?;
        #[cfg(unix)]
        std::fs::File::open(dir)?.sync_all()?;
    }
    offline(home, name).map(|_| ())
}
