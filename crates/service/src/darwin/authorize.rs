//! Bootstrap only from explicit TUN authorization. Probes and background
//! reconciliation may connect to a live grant, but never show a prompt.
use super::ClientError;
use sha2::{Digest as _, Sha256};
use std::{fs::File, io::Read as _, path::Path};

const SCRIPT: &str = include_str!("authorize.sh");
const PROMPT: &str = include_str!("authorize.applescript");

fn verify(path: &Path, pin: Option<&str>) -> Result<String, ClientError> {
    const MAX: u64 = 64 * 1024 * 1024;
    let mut expected = [0; 32];
    hex::decode_to_slice(pin.ok_or(ClientError::NotInstalled)?, &mut expected)
        .map_err(|_invalid| ClientError::UntrustedServer)?;
    use rustix::fs::{open, Mode, OFlags};
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK;
    let mut file =
        File::from(open(path, flags, Mode::empty()).map_err(|_io| ClientError::NotInstalled)?);
    let meta = file.metadata().map_err(|_io| ClientError::NotInstalled)?;
    if !meta.is_file() || !(1..=MAX).contains(&meta.len()) {
        return Err(ClientError::UntrustedServer);
    }
    let mut digest = Sha256::new();
    let mut buffer = [0; 8192];
    let mut remaining = meta.len();
    while remaining > 0 {
        let count = file
            .read(&mut buffer)
            .map_err(|_io| ClientError::NotInstalled)?;
        if count == 0 || count as u64 > remaining {
            return Err(ClientError::UntrustedServer);
        }
        digest.update(buffer.get(..count).ok_or(ClientError::UntrustedServer)?);
        remaining -= count as u64;
    }
    if <[u8; 32]>::from(digest.finalize()) != expected {
        return Err(ClientError::UntrustedServer);
    }
    Ok(hex::encode(expected))
}

#[cfg(target_os = "macos")]
impl super::peer::Desktop {
    pub fn caller() -> Result<Self, ClientError> {
        let pid = std::process::id();
        let (started, uid) = super::peer::identity(pid).ok_or(ClientError::AccessDenied)?;
        Self::verified(uid, pid, started).ok_or(ClientError::AccessDenied)
    }

    pub fn authorize(self) -> Result<super::Connection, ClientError> {
        use std::{
            process::{Command, Stdio},
            sync::Mutex,
            thread::sleep,
            time::{Duration, Instant},
        };
        static PROMPT_LOCK: Mutex<()> = Mutex::new(());
        let _grant = PROMPT_LOCK
            .try_lock()
            .map_err(|_lock| ClientError::AccessDenied)?;
        match self.connect() {
            Err(ClientError::NotRunning) => {}
            other => return other,
        }
        let exe = std::env::current_exe().map_err(|_io| ClientError::NotInstalled)?;
        let host = exe
            .parent()
            .and_then(Path::parent)
            .ok_or(ClientError::NotInstalled)?
            .join("Resources/bundled/zephyr-service.bin");
        let pin = verify(&host, option_env!("ZEPHYR_DARWIN_HOST_SHA256"))?;
        let mut prompt = Command::new("/usr/bin/osascript")
            .args(["-e", PROMPT, SCRIPT, "zephyr"])
            .args([
                self.uid.to_string(),
                self.pid.to_string(),
                self.started.to_string(),
            ])
            .arg(host)
            .arg(pin)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|_io| ClientError::AccessDenied)?;
        let start = Instant::now();
        loop {
            match prompt.try_wait() {
                Ok(Some(status)) if status.success() => break,
                Ok(Some(_)) => return Err(ClientError::AccessDenied),
                Ok(None) if start.elapsed() < Duration::from_secs(60) => {
                    sleep(Duration::from_millis(50));
                }
                Ok(None) | Err(_) => {
                    let _cancel = prompt.kill();
                    let _exit = prompt.wait();
                    return Err(ClientError::TimedOut { step: "authorize" });
                }
            }
        }
        let started = Instant::now();
        loop {
            match self.connect() {
                Err(ClientError::NotRunning)
                    if started.elapsed() < crate::timeouts::CONNECT_TIMEOUT =>
                {
                    sleep(Duration::from_millis(25));
                }
                other => return other,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn authorization_requires_the_build_pin_before_prompting() -> std::io::Result<()> {
        let file = tempfile::NamedTempFile::new()?;
        let pin = hex::encode(Sha256::digest(b"host"));
        assert_eq!(verify(file.path(), None), Err(ClientError::NotInstalled));
        assert_eq!(
            verify(file.path(), Some(&pin)),
            Err(ClientError::UntrustedServer)
        );
        std::fs::write(file.path(), b"host")?;
        assert_eq!(verify(file.path(), Some(&pin)), Ok(pin.clone()));
        let temp = tempfile::tempdir()?;
        let alias = temp.path().join("link");
        std::os::unix::fs::symlink(file.path(), &alias)?;
        assert!(verify(&alias, Some(&pin)).is_err());
        std::fs::write(file.path(), b"edit")?;
        assert_eq!(
            verify(file.path(), Some(&pin)),
            Err(ClientError::UntrustedServer)
        );
        assert!(PROMPT.contains("quoted form of"));
        assert!(std::process::Command::new("/bin/sh")
            .args(["-n", "-c", SCRIPT])
            .status()?
            .success());
        Ok(())
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn authorization_arguments_remain_literals_without_requesting_privileges() -> std::io::Result<()>
    {
        let (prefix, _) = PROMPT
            .split_once("do shell script")
            .ok_or(std::io::ErrorKind::InvalidData)?;
        let render = format!("{prefix}return cmd\nend run");
        let path = "/Applications/Zephyr's App/$HOME/host.bin";
        let output = std::process::Command::new("/usr/bin/osascript")
            .args(["-e", &render, "printf '%s' \"$1\"", "zephyr", path])
            .output()?;
        assert!(output.status.success());
        let command =
            std::str::from_utf8(&output.stdout).map_err(|_utf| std::io::ErrorKind::InvalidData)?;
        let check = std::process::Command::new("/bin/sh")
            .args(["-c", command])
            .output()?;
        assert!(check.status.success());
        assert_eq!(check.stdout, path.as_bytes());
        Ok(())
    }
}
