//! A process can outlive the GUI, including after a parent-death signal.
//! Pass a private, empty, read-only file as stdin. These builds take their
//! configuration from a file and see EOF on stdin. The child's open file
//! description owns the Unix flock or the Windows deny-share reservation.
//! Never explicitly unlock it from the parent or pass it to checks/helpers.
use super::{invalid, open_private, write_new_private_file, Store, DIRECTORY, RECORD};
use std::{
    fs::File,
    io::{self, Read as _},
    path::Path,
};

const PRIMARY: &str = "primary.v1";

pub(super) fn initialize(root: &Path) -> io::Result<()> {
    // Once an unfinished transition exists, disappearance is ambiguous. A
    // cancelled first reservation is different. Its normal, empty journal
    // must be allowed to recreate the lease so ordinary launches do not stay
    // blocked forever after the candidate was discarded.
    if root.join(PRIMARY).try_exists()? || !record_allows_recreate(root)? {
        return Ok(());
    }
    match write_new_private_file(&root.join(PRIMARY), &[]) {
        Ok(()) => {
            #[cfg(unix)]
            File::open(root)?.sync_all()?;
            Ok(())
        }
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        Err(error) => Err(error),
    }
}

fn record_allows_recreate(root: &Path) -> io::Result<bool> {
    let path = root.join(RECORD);
    let file = match open_private(&path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(true),
        Err(error) => return Err(error),
    };
    let mut bytes = Vec::new();
    file.take(super::LIMIT + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > super::LIMIT {
        return Err(invalid());
    }
    let (sum, body) = bytes.split_at_checked(32).ok_or_else(invalid)?;
    if sum != super::checksum(RECORD, body) {
        return Err(invalid());
    }
    let (journal, _): (
        zephyr_kernel::recovery::Journal,
        Vec<([u8; 16], Vec<[u8; 32]>)>,
    ) = serde_json::from_slice(body).map_err(|_malformed| invalid())?;
    Ok(journal.resume() == zephyr_kernel::recovery::Resume::Normal
        && journal.active().is_none()
        && journal.pending_start().is_none())
}

pub(crate) fn primary_input(home: &Path) -> io::Result<File> {
    #[cfg(unix)]
    let root = &crate::private::private_directory(home, DIRECTORY)?;
    #[cfg(windows)]
    let directory = crate::windows::PrivateDirectory::persistent(home, DIRECTORY)?;
    #[cfg(windows)]
    let root = directory.path();
    initialize(root)?;
    exclusive(&root.join(PRIMARY))
}

fn exclusive(path: &Path) -> io::Result<File> {
    #[cfg(unix)]
    let file = {
        use crate::private::{identity, open_private};
        use rustix::fs::{open, Mode, OFlags};
        let flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK;
        let file = File::from(open(path, flags, Mode::empty())?);
        file.try_lock()?;
        if identity(&file)? != identity(&open_private(path)?)? {
            return Err(invalid());
        }
        file
    };
    #[cfg(windows)]
    let file = {
        use std::os::windows::fs::OpenOptionsExt as _;
        use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
        let file = File::options()
            .read(true)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .share_mode(0)
            .open(path)?;
        crate::windows::verify_file(&file)?;
        file
    };
    if file.metadata()?.len() != 0 {
        return Err(invalid());
    }
    Ok(file)
}

impl Store {
    /// Only while holding the journal writer. Check again at admission and
    /// obtain the actual lease in the launched process before execution.
    pub fn require_retired(&self) -> io::Result<()> {
        self.verify()?;
        exclusive(&self.root.join(PRIMARY)).map(drop)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zephyr_kernel::recovery::Journal;

    #[test]
    fn startup_refuses_a_busy_or_missing_lease_before_reconciling_stop() -> io::Result<()> {
        let home = tempfile::tempdir()?;
        let mut store = Store::acquire(home.path())?;
        let journal = store.update(&Journal::default(), Journal::stop)?;
        let path = store.root.join(PRIMARY);
        let child = primary_input(home.path())?;
        assert!(store.require_retired().is_err());
        assert!(primary_input(home.path()).is_err());
        Store::request_stop(home.path())?;
        drop(store);
        assert!(Store::startup(home.path()).is_err());
        drop(child);
        let reopened = Store::acquire(home.path())?;
        assert_eq!(reopened.read()?, journal);
        assert!(reopened.stop_requested()?);
        reopened.require_retired()?;
        drop(reopened);
        std::fs::remove_file(path)?;
        assert!(Store::startup(home.path()).is_err());
        assert!(primary_input(home.path()).is_err());
        Ok(())
    }

    #[test]
    fn cancelled_first_reservation_recreates_the_ordinary_launch_lease() -> io::Result<()> {
        let home = tempfile::tempdir()?;
        let mut store = Store::acquire(home.path())?;
        let stopped = store.update(&Journal::default(), Journal::stop)?;
        store.update(&stopped, Journal::start_after_stop)?;
        let path = store.root.join(PRIMARY);
        std::fs::remove_file(&path)?;
        drop(store);
        assert!(primary_input(home.path()).is_ok());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn lease_survives_parent_handle_drop_and_ends_at_process_exit() -> io::Result<()> {
        let home = tempfile::tempdir()?;
        let mut child = std::process::Command::new("sleep")
            .arg("10")
            .stdin(primary_input(home.path())?)
            .spawn()?;
        let busy = Store::startup(home.path()).is_err();
        child.kill()?;
        child.wait()?;
        assert!(busy);
        assert!(Store::startup(home.path())?.is_some());
        Ok(())
    }
}
