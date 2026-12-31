//! The sandbox profile is constant. User-controlled paths are parameters,
//! never interpolated into the sandbox language.
use super::{invalid, Command, Path};
use crate::{probe::check_active, provider_file::Version};
use std::{
    ffi::OsString,
    fs::{File, Permissions},
    io::{self, Write as _},
    os::unix::fs::{FileExt as _, PermissionsExt as _},
};

const WRAPPER: &str = "/usr/bin/sandbox-exec";
const PROFILE: &str = r#"(version 1)
(deny default (with no-log))
(allow process-exec (literal (param "EXE")))
(allow sysctl-read)
(allow file-read-metadata)
; dyld opens the root directory at startup. Never grant its descendants.
(allow file-read* (literal "/"))
(allow file-read* file-map-executable
    (literal (param "EXE")) (subpath "/usr/lib") (subpath "/System/Library"))
(allow file-read* (subpath (param "WORK"))
    (literal "/dev/null") (literal "/dev/random") (literal "/dev/urandom"))
"#;

fn command(exe: &Path, work: &Path) -> Command {
    let mut child = Command::new(WRAPPER);
    let mut binary = OsString::from("EXE=");
    binary.push(exe);
    let mut directory = OsString::from("WORK=");
    directory.push(work);
    child
        .env_clear()
        .current_dir(work)
        .arg("-D")
        .arg(binary)
        .arg("-D")
        .arg(directory)
        .args(["-p", PROFILE])
        .arg(exe);
    child
}

// sandbox-exec takes a path, not an executable descriptor. Copy from the
// held inode, without changing its cursor, and verify the actual staged file.
fn stage(
    source: &File,
    expected: &str,
    work: &Path,
    active: &dyn Fn() -> bool,
) -> io::Result<(tempfile::TempPath, File, Version)> {
    let mut output = tempfile::Builder::new()
        .prefix(".check-")
        .tempfile_in(work)?;
    let size = source.metadata()?.len();
    if !(1..=crate::MAX_UNPACKED).contains(&size) {
        return Err(invalid());
    }
    let mut offset = 0;
    let mut block = [0; 16384];
    while offset < size {
        check_active(active)?;
        let count = source.read_at(&mut block, offset)?;
        offset += count as u64;
        if count == 0 || offset > size {
            return Err(invalid());
        }
        output.write_all(block.get(..count).ok_or_else(invalid)?)?;
    }
    output
        .as_file()
        .set_permissions(Permissions::from_mode(0o500))?;
    // Some filesystems commit timestamps only when the last writer closes.
    let id = crate::private::identity(output.as_file())?;
    let path = output.into_temp_path();
    let file = super::super::open_below(work, super::super::name(&path)?)?;
    let version = Version::read(&file)?;
    if crate::private::identity(&file)? != id
        || file.metadata()?.permissions().mode() & 0o7777 != 0o500
        || super::super::digest(&file, active)? != expected
        || Version::read(&file)? != version
    {
        return Err(invalid());
    }
    Ok((path, file, version))
}

#[cfg(target_os = "macos")]
pub(super) fn isolated(
    launch: &super::BundledLaunch,
    work: &Path,
    bytes: &[u8],
    active: &dyn Fn() -> bool,
) -> io::Result<()> {
    use super::{Startup, Stdio};
    use std::os::unix::fs::MetadataExt as _;
    let meta = Path::new(WRAPPER).symlink_metadata()?;
    if !meta.is_file() || meta.uid() != 0 || meta.mode() & 0o6022 != 0 {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    let directory = work.canonicalize()?;
    let (exe, file, version) = stage(
        &launch.installed.executable,
        &launch.identity().executable_sha256,
        &directory,
        active,
    )?;
    let mut child = command(&exe, &directory);
    child.args(super::check_args(launch, Startup::PATH)?);
    Startup::new(bytes)?.attach(&mut child, Stdio::null())?;
    let confirm = || {
        launch.confirm()?;
        if Version::read(&file)? != version || Version::read(&File::open(&exe)?)? != version {
            return Err(invalid());
        }
        Ok(())
    };
    confirm()?;
    crate::probe::check_status(&mut child, active)?;
    confirm()?;
    exe.close()
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest as _, Sha256};
    use std::io::Seek as _;

    #[cfg(target_os = "macos")]
    #[test]
    fn native_sandbox_denies_network_writes_and_live_files() -> io::Result<()> {
        use std::{fs, io::Read as _, net::TcpListener, process::Stdio};
        const CHILD: &str = "ZEPHYR_SANDBOX_TEST";
        const DONE: &str = "sandbox assertions complete";
        if let Some(outside) = std::env::var_os(CHILD) {
            let mut input = Vec::new();
            io::stdin().read_to_end(&mut input)?;
            assert_eq!(input, b"synthetic");
            assert_eq!(fs::read("dependency")?, b"checked");
            assert!(fs::read(outside).is_err());
            assert!(fs::write("dependency", b"changed").is_err());
            assert!(TcpListener::bind("127.0.0.1:0").is_err());
            writeln!(io::stdout(), "{DONE}")?;
            return Ok(());
        }
        let root = tempfile::tempdir()?;
        let work = root.path().canonicalize()?.join("work");
        fs::create_dir(&work)?;
        fs::write(work.join("dependency"), b"checked")?;
        let outside = root.path().join("live");
        fs::write(&outside, b"private")?;
        let source = File::open(std::env::current_exe()?)?;
        let pin = super::super::super::digest(&source, &|| true)?;
        let (exe, _file, _version) = stage(&source, &pin, &work, &|| true)?;
        let mut child = command(&exe, &work);
        child.env(CHILD, outside).args([
            "native_sandbox_denies_network_writes_and_live_files",
            "--test-threads=1",
            "--nocapture",
        ]);
        // Only this synthetic child may report sandbox and test harness errors.
        super::super::Startup::new(b"synthetic")?.attach(&mut child, Stdio::inherit())?;
        let output = crate::probe::sandbox_fixture_output(&mut child)?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains(DONE),
            "sandbox child {}: {stdout}",
            output.status
        );
        assert_eq!(fs::read(work.join("dependency"))?, b"checked");
        Ok(())
    }

    #[test]
    fn paths_are_data_and_cannot_modify_the_profile() {
        let work = Path::new("/private/work\") (allow network*)");
        let exe = work.join(".check-abc");
        let child = command(&exe, work);
        assert_eq!(child.get_program(), WRAPPER);
        assert_eq!(child.get_current_dir(), Some(work));
        assert!(child.get_args().eq([
            "-D",
            "EXE=/private/work\") (allow network*)/.check-abc",
            "-D",
            "WORK=/private/work\") (allow network*)",
            "-p",
            PROFILE,
            "/private/work\") (allow network*)/.check-abc",
        ]));
        assert!(PROFILE.contains("(deny default"));
        assert!(PROFILE.contains(r#"(allow file-read* (literal "/"))"#));
        assert!(!PROFILE.contains(r#"(subpath "/")"#));
        for forbidden in ["network", "mach-lookup", "file-write", "process-fork"] {
            assert!(!PROFILE.contains(forbidden));
        }
    }

    #[test]
    fn staged_executable_uses_original_handle_and_rejects_wrong_pin() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let work = tempfile::tempdir()?;
        let source = dir.path().join("kernel");
        let bytes = b"pinned kernel";
        std::fs::write(&source, bytes)?;
        let mut held = File::open(&source)?;
        held.seek(io::SeekFrom::End(0))?;
        std::fs::remove_file(&source)?;
        std::fs::write(source, b"replacement")?;
        let pin = hex::encode(Sha256::digest(bytes));
        assert!(stage(&held, "wrong", work.path(), &|| true).is_err());
        assert!(
            matches!(stage(&held, &pin, work.path(), &|| false), Err(e) if e.kind() == io::ErrorKind::Interrupted)
        );
        let (exe, file, version) = stage(&held, &pin, work.path(), &|| true)?;
        assert_eq!(std::fs::read(&exe)?, bytes);
        assert_eq!(file.metadata()?.permissions().mode() & 0o777, 0o500);
        assert!(Version::read(&file)? == version);
        assert_eq!(held.stream_position()?, bytes.len() as u64);
        exe.close()?;
        assert_eq!(work.path().read_dir()?.count(), 0);
        Ok(())
    }
}
