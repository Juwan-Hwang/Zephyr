//! A process can outlive the GUI, including after a parent-death signal.
//! Pass a private, empty, read-only file as stdin (stderr for bundled
//! processes reading configuration from stdin). The child's open file
//! description owns the Unix flock or the Windows deny-share reservation.
//! Never explicitly unlock it from the parent or pass it to checks/helpers.
use super::{invalid, write_new_private_file, Store, DIRECTORY, RECORD};
use std::{fs::File, io, path::Path};

const PRIMARY: &str = "primary.v1";

pub(super) fn initialize(root: &Path) -> io::Result<()> {
    // Once a transition exists, disappearance is ambiguous. Never recreate
    // a missing lease while an untracked process could still own its inode.
    if root.join(RECORD).try_exists()? || root.join(PRIMARY).try_exists()? {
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

pub(crate) fn primary_input(home: &Path) -> io::Result<File> {
    slot_input(home, DIRECTORY)
}

/// One auxiliary process per installation, across profiles and releases.
/// Keep its descriptor and directory separate from the primary journal.
#[cfg(feature = "singbox")]
pub(crate) fn helper_input(home: &Path) -> io::Result<File> {
    slot_input(home, ".helper-lease")
}

fn slot_input(home: &Path, directory_name: &str) -> io::Result<File> {
    #[cfg(unix)]
    let root = &crate::private::private_directory(home, directory_name)?;
    #[cfg(windows)]
    let directory = crate::windows::PrivateDirectory::persistent(home, directory_name)?;
    #[cfg(windows)]
    let root = directory.path();
    initialize(root)?;
    exclusive(&root.join(PRIMARY))
}

#[cfg(unix)]
fn open_input(path: &Path) -> io::Result<File> {
    use rustix::fs::{open, Mode, OFlags};
    let flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK;
    Ok(File::from(open(path, flags, Mode::empty())?))
}

/// Transfer an unlocked read-only descriptor during host preparation.
/// Never recreate a missing slot or contend with a serving predecessor.
#[cfg(any(target_os = "macos", all(test, unix)))]
fn host_witness(home: &Path) -> io::Result<File> {
    use crate::private::{identity, open_private, private_directory};
    let path = private_directory(home, DIRECTORY)?.join(PRIMARY);
    let file = open_input(&path)?;
    if file.metadata()?.len() != 0 || identity(&file)? != identity(&open_private(&path)?)? {
        return Err(invalid());
    }
    Ok(file)
}

/// Keep only the identity in the GUI. A duplicate of the transferred open
/// file description would keep the child's flock alive after its death.
#[cfg(any(target_os = "macos", all(test, unix)))]
pub struct HostWitness((u64, u64));

#[cfg(any(target_os = "macos", all(test, unix)))]
impl HostWitness {
    pub fn prepare(home: &Path) -> io::Result<(Self, File)> {
        let file = host_witness(home)?;
        Ok((Self(crate::private::identity(&file)?), file))
    }

    pub fn confirm(&self, home: &Path) -> io::Result<()> {
        self.reopen(home).map(drop)
    }

    pub fn reopen(&self, home: &Path) -> io::Result<File> {
        let file = host_witness(home)?;
        if self.0 != crate::private::identity(&file)? {
            return Err(invalid());
        }
        Ok(file)
    }
}

#[cfg(unix)]
fn lock_primary(path: &Path, mut pause: impl FnMut(std::time::Duration)) -> io::Result<File> {
    use crate::private::{identity, open_private};
    let file = open_input(path)?;
    // An unrelated fork can retain a CLOEXEC duplicate until exec even
    // after wait() reaped the primary. Never unlock a transferred lease.
    // Retry only contention, on this descriptor, with a 15 ms sleep budget.
    let mut delays = [1, 2, 4, 8].into_iter();
    loop {
        match file.try_lock() {
            Ok(()) => break,
            Err(std::fs::TryLockError::WouldBlock) => {
                let ms = delays.next().ok_or(io::ErrorKind::WouldBlock)?;
                pause(std::time::Duration::from_millis(ms));
            }
            Err(error) => return Err(error.into()),
        }
    }
    if identity(&file)? != identity(&open_private(path)?)? {
        return Err(invalid());
    }
    Ok(file)
}

fn exclusive(path: &Path) -> io::Result<File> {
    #[cfg(unix)]
    let file = lock_primary(path, std::thread::sleep)?;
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
    /// Reserve the same primary slot for a restored bundled process as for
    /// extensions. Pass directly to the launch plan, never keep a parent-side copy.
    pub fn bundled_input(&self) -> io::Result<std::process::Stdio> {
        self.verify()?;
        Ok(exclusive(&self.root.join(PRIMARY))?.into())
    }

    /// Only while holding the journal writer. Check again at admission and
    /// obtain the actual lease in the launched process before execution.
    pub fn require_retired(&self) -> io::Result<()> {
        self.verify()?;
        let probe = exclusive(&self.root.join(PRIMARY))?;
        // This handle is only a probe. Unlike primary_input it can never
        // reach a supervised process. Release even across unrelated forks.
        #[cfg(unix)]
        probe.unlock()?;
        drop(probe);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zephyr_kernel::recovery::Journal;

    #[cfg(feature = "singbox")]
    #[test]
    fn helper_excludes_only_other_helpers() -> io::Result<()> {
        let home = tempfile::tempdir()?;
        let primary = primary_input(home.path())?;
        let helper = helper_input(home.path())?;
        assert!(helper_input(home.path()).is_err());
        drop(helper);
        let next = helper_input(home.path())?;
        assert!(primary_input(home.path()).is_err());
        drop(primary);
        assert!(helper_input(home.path()).is_err());
        drop(next);
        Ok(())
    }

    #[test]
    fn startup_refuses_a_busy_or_missing_lease_before_reconciling_stop() -> io::Result<()> {
        let home = tempfile::tempdir()?;
        let mut store = Store::acquire(home.path())?;
        let journal = store.update(&Journal::default(), Journal::stop)?;
        let path = store.root.join(PRIMARY);
        let child = primary_input(home.path())?;
        assert!(store.require_retired().is_err());
        assert!(store.bundled_input().is_err());
        assert!(primary_input(home.path()).is_err());
        Store::request_stop(home.path())?;
        drop(store);
        assert!(Store::startup(home.path()).is_err());
        drop(child);
        let reopened = Store::acquire(home.path())?;
        assert_eq!(reopened.read()?, journal);
        assert!(reopened.stop_requested()?);
        reopened.require_retired()?;
        let restored = reopened.bundled_input()?;
        assert!(primary_input(home.path()).is_err());
        assert!(reopened.require_retired().is_err());
        drop(restored);
        reopened.require_retired()?;
        drop(reopened);
        std::fs::remove_file(path)?;
        assert!(Store::startup(home.path()).is_err());
        assert!(primary_input(home.path()).is_err());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn host_preparation_witness_is_unlocked_and_never_recreates_the_slot() -> io::Result<()> {
        let home = tempfile::tempdir()?;
        assert!(host_witness(home.path()).is_err());
        let serving = primary_input(home.path())?;
        let (identity, witness) = HostWitness::prepare(home.path())?;
        identity.confirm(home.path())?;
        assert!(matches!(
            witness.try_lock(),
            Err(std::fs::TryLockError::WouldBlock)
        ));
        drop(serving);
        let next = primary_input(home.path())?;
        drop(next);
        let slot = home.path().join(DIRECTORY).join(PRIMARY);
        std::fs::rename(&slot, home.path().join("moved"))?;
        assert!(host_witness(home.path()).is_err());
        write_new_private_file(&slot, &[])?;
        assert!(identity.confirm(home.path()).is_err());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn retirement_retries_only_until_the_last_duplicate_closes() -> io::Result<()> {
        let home = tempfile::tempdir()?;
        let child = primary_input(home.path())?;
        let path = home.path().join(DIRECTORY).join(PRIMARY);
        let mut duplicate = Some(child.try_clone()?);
        drop(child);
        let mut delays = Vec::new();
        let busy = lock_primary(&path, |delay| delays.push(delay.as_millis()));
        assert!(matches!(busy, Err(e) if e.kind() == io::ErrorKind::WouldBlock));
        assert_eq!(delays, [1, 2, 4, 8]);
        // Unrelated tests can fork between try_clone and close. Give their
        // CLOEXEC copies the same bounded release window as production.
        let probe = lock_primary(&path, |delay| {
            drop(duplicate.take());
            std::thread::sleep(delay);
        })?;
        assert!(duplicate.is_none());
        probe.unlock()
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
