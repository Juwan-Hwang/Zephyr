//! A crashed handoff cannot rely on `TempPath::drop`. Only the promoted
//! delivery may acquire a directory entry; the startup image never does.
use crate::invalid;
use rustix::fs::{self, AtFlags, MemfdFlags, Mode, OFlags, SealFlags};
use std::{
    fs::File,
    io::{self, Write as _},
    os::{
        fd::AsRawFd as _,
        unix::fs::{FileExt as _, MetadataExt as _},
    },
    path::Path,
    sync::Arc,
};

fn descriptor(file: &File) -> String {
    format!("/proc/self/fd/{}", file.as_raw_fd())
}

// Some FUSE servers acknowledge linkat and fsync, then delete the linked
// O_TMPFILE inode on last close. Refuse before writing secrets or retiring
// the predecessor. An immediate stat can still hit a positive dentry cache.
fn is_fuse(home: &File) -> io::Result<bool> {
    Ok(fs::fstatfs(home)?.f_type == 0x6573_5546) // FUSE_SUPER_MAGIC
}

pub(super) struct Trial {
    file: File,
    expected: Arc<[u8]>,
}

impl Trial {
    pub(super) fn new(home: &File, expected: Arc<[u8]>) -> io::Result<Self> {
        if is_fuse(home)? {
            return Err(io::ErrorKind::Unsupported.into());
        }
        let mut file = File::from(fs::openat(
            home,
            ".",
            OFlags::TMPFILE | OFlags::RDWR | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        )?);
        file.write_all(&expected)?;
        file.sync_all()?;
        let staged = Self { file, expected };
        staged.confirm()?;
        Ok(staged)
    }

    pub(super) const fn file(&self) -> &File {
        &self.file
    }

    pub(super) fn confirm(&self) -> io::Result<()> {
        let meta = self.file.metadata()?;
        if meta.nlink() != 0
            || meta.mode() & 0o777 != 0o600
            || meta.len() != self.expected.len() as u64
        {
            return Err(invalid());
        }
        Ok(())
    }

    pub(super) fn publish(&self, home: &File, rendered: &Path) -> io::Result<()> {
        self.confirm()?;
        let mut buffer = [0; 8192];
        let mut offset = 0;
        for chunk in self.expected.chunks(buffer.len()) {
            let part = buffer.get_mut(..chunk.len()).ok_or_else(invalid)?;
            self.file.read_exact_at(part, offset)?;
            if part != chunk {
                return Err(invalid());
            }
            offset += chunk.len() as u64;
        }
        // AT_EMPTY_PATH needs capabilities. Follow only our own held fd and
        // resolve the exclusive destination against the verified home handle.
        fs::linkat(
            fs::CWD,
            descriptor(&self.file),
            home,
            super::super::name(rendered)?,
            AtFlags::SYMLINK_FOLLOW,
        )?;
        let current = rendered.symlink_metadata()?;
        let held = self.file.metadata()?;
        if (current.dev(), current.ino()) != (held.dev(), held.ino()) || held.nlink() != 1 {
            return Err(invalid());
        }
        // Linking changed the inode metadata after the initial data sync.
        self.file.sync_all()?;
        home.sync_all()
    }
}

pub(super) struct Startup(File);

impl Startup {
    pub(super) const PATH: &'static str = "/proc/self/fd/2";
    const SEALS: SealFlags = SealFlags::WRITE
        .union(SealFlags::GROW)
        .union(SealFlags::SHRINK)
        .union(SealFlags::SEAL);

    pub(super) fn new(bytes: &[u8]) -> io::Result<Self> {
        let mut file = File::from(fs::memfd_create(
            "zephyr-start",
            MemfdFlags::CLOEXEC | MemfdFlags::ALLOW_SEALING,
        )?);
        fs::fchmod(&file, Mode::RUSR)?;
        file.write_all(bytes)?;
        fs::fcntl_add_seals(&file, Self::SEALS)?;
        Ok(Self(File::open(descriptor(&file))?))
    }

    pub(super) fn confirm(&self) -> io::Result<()> {
        if !fs::fcntl_get_seals(&self.0)?.contains(Self::SEALS) {
            return Err(invalid());
        }
        Ok(())
    }

    pub(super) fn reader(&self) -> io::Result<File> {
        self.confirm()?;
        self.0.try_clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{env, process::Command};

    const MARKER: &[u8] = b"secret: synthetic-interruption-fixture";

    #[test]
    fn abrupt_exit_leaves_only_the_original_draft() -> io::Result<()> {
        const CHILD: &str = "ZEPHYR_ANONYMOUS_TEST_CHILD";
        if env::var_os(CHILD).is_some() {
            let dir = File::open(".")?;
            let staged = Trial::new(&dir, MARKER.into());
            if is_fuse(&dir)? {
                assert!(matches!(staged, Err(e) if e.kind() == io::ErrorKind::Unsupported));
            } else {
                staged.as_ref().map_err(io::Error::kind)?.confirm()?;
            }
            let closed = Startup::new(MARKER)?;
            closed.confirm()?;
            assert!(closed.reader()?.write_all(b"log").is_err());
            std::process::exit(37);
        }
        let home = tempfile::tempdir()?;
        let draft = home.path().join("run_config.yaml");
        std::fs::write(&draft, b"user draft")?;
        let original = draft.metadata()?.ino();
        let status = Command::new(env::current_exe()?)
            .arg("abrupt_exit_leaves_only_the_original_draft")
            .env(CHILD, "1")
            .current_dir(home.path())
            .status()?;
        assert_eq!(status.code(), Some(37));
        assert_eq!(home.path().read_dir()?.count(), 1);
        assert_eq!(draft.metadata()?.ino(), original);
        assert_eq!(std::fs::read(draft)?, b"user draft");
        Ok(())
    }

    #[test]
    fn only_checked_bytes_can_be_published_once() -> io::Result<()> {
        let home = tempfile::tempdir()?;
        let dir = File::open(home.path())?;
        let draft = home.path().join("run_config.yaml");
        if is_fuse(&dir)? {
            let result = Trial::new(&dir, MARKER.into());
            assert!(matches!(result, Err(e) if e.kind() == io::ErrorKind::Unsupported));
            assert_eq!(home.path().read_dir()?.count(), 0);
            return Ok(());
        }
        let altered = Trial::new(&dir, MARKER.into())?;
        altered.file.write_all_at(b"X", 0)?;
        assert!(altered.publish(&dir, &draft).is_err());
        assert!(!draft.try_exists()?);
        let staged = Trial::new(&dir, MARKER.into())?;
        staged.publish(&dir, &draft)?;
        drop(staged);
        assert_eq!(home.path().read_dir()?.count(), 1);
        let other = Trial::new(&dir, b"other".as_slice().into())?;
        assert!(other.publish(&dir, &draft).is_err());
        assert_eq!(std::fs::read(draft)?, MARKER);
        Ok(())
    }
}
