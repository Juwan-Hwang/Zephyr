//! Feed mihomo's `-f -` from a fresh, read-only handle on every launch.
//! Never publish the controller-only configuration in the ordinary home.
use crate::{invalid, recovery::codec::DOCUMENT};
use std::{
    fs::File,
    io::{self, Write as _},
    process::{Command, Stdio},
};

pub(super) struct Startup(Box<[u8]>);

impl Startup {
    pub(super) const PATH: &'static str = "-";

    pub(super) fn new(bytes: &[u8]) -> io::Result<Self> {
        validate(bytes)?;
        Ok(Self(bytes.into()))
    }

    pub(super) fn confirm(&self) -> io::Result<()> {
        validate(&self.0)
    }

    pub(super) fn attach(&self, command: &mut Command, lease: Stdio) -> io::Result<()> {
        command.stdin(self.reader()?).stderr(lease);
        Ok(())
    }

    pub(super) fn reader(&self) -> io::Result<File> {
        self.confirm()?;
        reader(&self.0)
    }
}

fn validate(bytes: &[u8]) -> io::Result<()> {
    if !(1..=DOCUMENT).contains(&bytes.len()) {
        return Err(invalid());
    }
    Ok(())
}

#[cfg(unix)]
fn reader(bytes: &[u8]) -> io::Result<File> {
    use crate::private::identity;
    use rustix::fs::{open, Mode, OFlags};
    use std::os::unix::fs::MetadataExt as _;

    let temp = tempfile::NamedTempFile::new()?;
    let flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK;
    let input = File::from(open(temp.path(), flags, Mode::empty())?);
    if identity(&input)? != identity(temp.as_file())? {
        return Err(invalid());
    }
    // The namespace may contain only an empty file, even on abrupt exit.
    let (mut writer, path) = temp.into_parts();
    path.close()?;
    let meta = writer.metadata()?;
    if meta.mode() & 0o7777 != 0o600 || !meta.is_file() || meta.len() != 0 {
        return Err(invalid());
    }
    // Some filesystems retain a link for open, unlinked files. Do not
    // populate a file unless its anonymity is observable on the handle.
    if meta.nlink() != 0 {
        return Err(io::ErrorKind::Unsupported.into());
    }
    writer.write_all(bytes)?;
    Ok(input)
}

#[cfg(windows)]
#[allow(unsafe_code)]
fn reader(bytes: &[u8]) -> io::Result<File> {
    use aes_gcm::aead::Generate as _;
    use std::{
        io::Seek as _,
        os::windows::{
            fs::OpenOptionsExt as _,
            io::{AsRawHandle as _, FromRawHandle as _},
        },
    };
    use windows_sys::Win32::{
        Foundation::DuplicateHandle,
        Storage::FileSystem::{
            DELETE, FILE_ATTRIBUTE_TEMPORARY, FILE_FLAG_DELETE_ON_CLOSE,
            FILE_FLAG_OPEN_REPARSE_POINT, FILE_GENERIC_READ, FILE_GENERIC_WRITE, WRITE_DAC,
        },
        System::Threading::GetCurrentProcess,
    };

    let id = <[u8; 16]>::try_generate().map_err(|_rng| invalid())?;
    let path = std::env::temp_dir().join(format!(".zephyr-start-{}", hex::encode(id)));
    let mut writer = File::options()
        .write(true)
        .access_mode(FILE_GENERIC_READ | FILE_GENERIC_WRITE | WRITE_DAC | DELETE)
        .create_new(true)
        .share_mode(0)
        .attributes(FILE_ATTRIBUTE_TEMPORARY)
        .custom_flags(FILE_FLAG_DELETE_ON_CLOSE | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    crate::windows::protect(&writer)?;
    writer.write_all(bytes)?;
    writer.rewind()?;
    let mut raw = std::ptr::null_mut();
    // SAFETY: this pseudo-handle is borrowed for the current process.
    let process = unsafe { GetCurrentProcess() };
    // SAFETY: both pseudo-handles refer to this process. The file stays open
    // while DuplicateHandle writes the reduced-access handle to `raw`.
    let ok = unsafe {
        DuplicateHandle(
            process,
            writer.as_raw_handle(),
            process,
            &raw mut raw,
            FILE_GENERIC_READ,
            0,
            0,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the successful call returned a new handle owned by this process.
    let input = unsafe { File::from_raw_handle(raw) };
    drop(writer);
    crate::windows::verify_file(&input)?;
    Ok(input)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read as _;

    #[cfg(target_os = "linux")]
    fn retains_link() -> io::Result<bool> {
        use std::os::unix::fs::MetadataExt as _;
        let empty = tempfile::NamedTempFile::new()?;
        let reader = File::open(empty.path())?;
        let (writer, path) = empty.into_parts();
        path.close()?;
        let retained = writer.metadata()?.nlink() != 0;
        drop(reader);
        Ok(retained)
    }

    #[test]
    fn input_is_read_only_and_has_an_independent_cursor() -> io::Result<()> {
        let bytes = b"mixed-port: 0\nsecret: synthetic\n";
        assert!(Startup::new(&[]).is_err());
        let config = Startup::new(bytes)?;
        #[cfg(target_os = "linux")]
        if retains_link()? {
            assert!(matches!(reader(&config.0), Err(e) if e.kind() == io::ErrorKind::Unsupported));
            return Ok(());
        }
        for _ in 0..2 {
            let mut input = reader(&config.0)?;
            assert!(input.write_all(b"log").is_err());
            assert!(input.set_len(0).is_err());
            let mut actual = Vec::new();
            input.read_to_end(&mut actual)?;
            assert_eq!(actual, bytes);
            #[cfg(unix)]
            assert_eq!(std::os::unix::fs::MetadataExt::nlink(&input.metadata()?), 0);
        }
        Ok(())
    }

    #[test]
    fn child_reads_only_config_and_keeps_lease_until_exit() -> io::Result<()> {
        const CHILD: &str = "ZEPHYR_STDIN_LEASE_FIXTURE";
        const BYTES: &[u8] = b"mixed-port: 0\nsecret: synthetic\n";
        if std::env::var_os(CHILD).is_some() {
            let mut actual = Vec::new();
            io::stdin().read_to_end(&mut actual)?;
            assert_eq!(actual, BYTES);
            assert!(crate::recovery::primary_input(&std::env::current_dir()?).is_err());
            return Ok(());
        }
        let home = tempfile::tempdir()?;
        let config = Startup::new(BYTES)?;
        let lease = crate::recovery::primary_input(home.path())?;
        let mut command = Command::new(std::env::current_exe()?);
        command
            .current_dir(home.path())
            .env(CHILD, "1")
            .arg("child_reads_only_config_and_keeps_lease_until_exit")
            .arg("--nocapture");
        assert_eq!(Startup::PATH, "-");
        let attached = config.attach(&mut command, lease.into());
        #[cfg(target_os = "linux")]
        if retains_link()? {
            assert!(matches!(attached, Err(e) if e.kind() == io::ErrorKind::Unsupported));
            // A refused launch must release the lease without a spawn.
            drop(crate::recovery::primary_input(home.path())?);
            return Ok(());
        }
        attached?;
        let mut child = command.spawn()?;
        drop(command);
        assert!(child.wait()?.success());
        drop(crate::recovery::primary_input(home.path())?);
        Ok(())
    }
}
