//! Read-only verification of Linux file capabilities. A fresh installation
//! never grants privileges. TUN authorization is a separate, explicit action.
use crate::{invalid, VerifiedBuild};
use rustix::{fs::fgetxattr, io::Errno};
use std::{fs::File, io};
use zephyr_kernel::AuthorizationEvidence;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum FileCapabilities {
    Absent,
    Unsupported,
    Tun,
}

fn parse_capabilities(value: &[u8]) -> io::Result<FileCapabilities> {
    // Linux vfs_cap_data. Only accept the two effective capabilities used by
    // the desktop TUN authorization flow, no inheritable or upper bits.
    const PERMITTED: u32 = (1 << 10) | (1 << 12); // NET_BIND_SERVICE | NET_ADMIN
    let (chunks, tail) = value.as_chunks::<4>();
    let mut words = chunks.iter().copied().map(u32::from_le_bytes);
    if !tail.is_empty()
        || !matches!(
            (words.next(), chunks.len()),
            (Some(0x0200_0001), 5) | (Some(0x0300_0001), 6)
        )
        || words.next() != Some(PERMITTED)
        || words.any(|word| word != 0)
    {
        return Err(invalid());
    }
    Ok(FileCapabilities::Tun)
}

pub(super) fn inspect(file: &File) -> io::Result<FileCapabilities> {
    let mut value = [0_u8; 24];
    match fgetxattr(file, "security.capability", value.as_mut_slice()) {
        Ok(size) => parse_capabilities(value.get(..size).ok_or_else(invalid)?),
        Err(Errno::NODATA) => Ok(FileCapabilities::Absent),
        Err(Errno::NOTSUP) => Ok(FileCapabilities::Unsupported),
        Err(error) => Err(error.into()),
    }
}

impl VerifiedBuild {
    /// Validate the entire build before attaching file authorization evidence.
    /// This does not prove that an actual TUN device can be created.
    pub fn tun_authorization(&self) -> io::Result<AuthorizationEvidence> {
        self.authorization_with(inspect)
    }

    fn authorization_with(
        &self,
        read_caps: impl FnOnce(&File) -> io::Result<FileCapabilities>,
    ) -> io::Result<AuthorizationEvidence> {
        use std::os::unix::fs::MetadataExt as _;
        use std::time::{SystemTime, UNIX_EPOCH};
        let file = crate::verify_files(&self.dir, &self.plan)?;
        let caps = read_caps(&file)?;
        let actual = file.metadata()?;
        let current = self.executable().symlink_metadata()?;
        if !current.is_file() || actual.dev() != current.dev() || actual.ino() != current.ino() {
            return Err(invalid());
        }
        if caps != FileCapabilities::Tun {
            return Ok(AuthorizationEvidence::Unknown);
        }
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(io::Error::other)?;
        Ok(AuthorizationEvidence::Granted {
            platform: self.identity.platform,
            executable_sha256: self.identity.executable_sha256.clone(),
            checked_at_unix_ms: u64::try_from(now.as_millis()).map_err(io::Error::other)?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encoded(words: &[u32]) -> Vec<u8> {
        words.iter().flat_map(|value| value.to_le_bytes()).collect()
    }

    #[test]
    fn only_accepts_the_exact_desktop_grant() -> io::Result<()> {
        let valid = [0x0200_0001, 0x1400, 0, 0, 0];
        assert_eq!(parse_capabilities(&encoded(&valid))?, FileCapabilities::Tun);
        assert_eq!(
            parse_capabilities(&encoded(&[0x0300_0001, 0x1400, 0, 0, 0, 0]))?,
            FileCapabilities::Tun
        );
        for invalid_words in [
            vec![0x0200_0000, 0x1400, 0, 0, 0],
            vec![0x0200_0001, 0x1000, 0, 0, 0],
            vec![0x0200_0001, 0x3400, 0, 0, 0],
            vec![0x0200_0001, 0x1400, 1, 0, 0],
            vec![0x0200_0001, 0x1400, 0, 1, 0],
            vec![0x0200_0001, 0x1400, 0, 0],
            vec![0x0300_0001, 0x1400, 0, 0, 0, 1],
            vec![0x0200_0001, 0x1400, 0, 0, 0, 0],
        ] {
            assert!(parse_capabilities(&encoded(&invalid_words)).is_err());
        }
        Ok(())
    }

    #[test]
    fn replacement_during_authorization_cannot_inherit_the_verified_digest(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use std::{fs, os::unix::fs::MetadataExt as _};
        let root = tempfile::tempdir()?;
        let (plan, bytes) = crate::tests::fixture(b"lib", false)?;
        crate::StagedBuild::extract(root.path(), plan.clone(), &bytes)?.publish()?;
        let build = VerifiedBuild::open_plan(root.path(), plan)?;
        let path = build.executable();
        let original = path.metadata()?.ino();
        let replacement = root.path().join("replacement");
        fs::write(&replacement, b"different program")?;
        let mut observed = None;
        let evidence = build.authorization_with(|file| {
            fs::rename(replacement, &path)?;
            observed = Some(file.metadata()?.ino());
            Ok(FileCapabilities::Tun)
        });
        assert_eq!(observed, Some(original));
        assert_ne!(path.metadata()?.ino(), original);
        assert!(evidence.is_err_and(|error| error.kind() == io::ErrorKind::InvalidData));
        Ok(())
    }

    #[test]
    fn ordinary_files_never_establish_authorization() -> io::Result<()> {
        assert_ne!(inspect(&tempfile::tempfile()?)?, FileCapabilities::Tun);
        Ok(())
    }
}
