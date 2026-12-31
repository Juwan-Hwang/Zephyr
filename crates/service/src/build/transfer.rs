//! Darwin preparation body, following `PrepareCore` or `ReprepareRollback` on
//! an authenticated stream. No path, command, member name or companion count
//! crosses the boundary. Close the connection on any framing or policy error.
use super::{ErrorCode, StartCore, VerifiedInputs, MAX_CONFIG_BYTES};
use std::{
    fs::File,
    io::{self, Read, Write},
    path::Path,
};

fn member(path: &Path, limit: usize) -> Result<Vec<u8>, ErrorCode> {
    use rustix::fs::{open, Mode, OFlags};
    let flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK;
    let file = File::from(open(path, flags, Mode::empty()).map_err(|_io| ErrorCode::CoreMissing)?);
    let meta = file.metadata().map_err(|_io| ErrorCode::CoreMissing)?;
    let len = usize::try_from(meta.len()).map_err(|_size| ErrorCode::CoreMissing)?;
    if !meta.is_file() || !(1..=limit).contains(&len) {
        return Err(ErrorCode::CoreMissing);
    }
    let mut bytes = Vec::with_capacity(len);
    file.take(meta.len() + 1)
        .read_to_end(&mut bytes)
        .map_err(|_io| ErrorCode::CoreMissing)?;
    if bytes.len() != len {
        return Err(ErrorCode::CoreMissing);
    }
    Ok(bytes)
}

fn send(writer: &mut impl Write, bytes: &[u8]) -> io::Result<()> {
    let len = u32::try_from(bytes.len()).map_err(|_size| io::ErrorKind::InvalidInput)?;
    writer.write_all(&len.to_be_bytes())?;
    writer.write_all(bytes)
}

fn receive(reader: &mut impl Read, limit: usize) -> Result<Vec<u8>, ErrorCode> {
    let mut size = [0; 4];
    reader
        .read_exact(&mut size)
        .map_err(|_io| ErrorCode::InvalidRequest)?;
    let len = u32::from_be_bytes(size);
    if !(1..=limit).contains(&(len as usize)) {
        return Err(ErrorCode::InvalidRequest);
    }
    // Grow only as bytes arrive, not up front for an untrusted length.
    let mut bytes = Vec::new();
    reader
        .take(u64::from(len))
        .read_to_end(&mut bytes)
        .map_err(|_io| ErrorCode::InvalidRequest)?;
    if bytes.len() != len as usize {
        return Err(ErrorCode::InvalidRequest);
    }
    Ok(bytes)
}

impl VerifiedInputs {
    /// Read the checked installation as the desktop user. Companion names
    /// come only from the host's pin table, never a profile or IPC request.
    pub fn installed(start: &StartCore, delivered: &[u8], exe: &Path) -> Result<Self, ErrorCode> {
        let parent = exe
            .parent()
            .filter(|p| p.is_absolute())
            .ok_or(ErrorCode::CoreMissing)?;
        Self::read(start, delivered.to_vec(), |plan, name, limit| {
            if name == plan.install_name {
                member(exe, limit)
            } else {
                member(&parent.join(name), limit)
            }
        })
    }

    /// The desktop reads its own files. Send only the original delivery,
    /// then the executable and companions in the verifier's pinned order.
    pub fn send_snapshot(&self, writer: &mut impl Write) -> io::Result<()> {
        send(writer, self.delivered())?;
        let exe = self.plan.install_name;
        let bytes = self.members.get(exe).ok_or(io::ErrorKind::InvalidData)?;
        send(writer, bytes)?;
        for (name, member) in self.members() {
            if name != exe {
                send(writer, member)?;
            }
        }
        writer.flush()
    }

    /// The host independently verifies policy and all pins, including
    /// deriving the closed rollback input before accepting the executable.
    pub fn receive_snapshot(start: &StartCore, reader: &mut impl Read) -> Result<Self, ErrorCode> {
        let delivered = receive(reader, MAX_CONFIG_BYTES)?;
        Self::read(start, delivered, |_plan, _name, limit| {
            receive(reader, limit)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest as _, Sha256};

    #[test]
    fn desktop_rejects_links_and_oversized_or_empty_members() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("member");
        std::fs::write(&file, [])?;
        assert_eq!(member(&file, 2), Err(ErrorCode::CoreMissing));
        std::fs::write(&file, [1, 2])?;
        assert_eq!(member(&file, 1), Err(ErrorCode::CoreMissing));
        assert_eq!(member(&file, 2), Ok(vec![1, 2]));
        let link = dir.path().join("alias");
        std::os::unix::fs::symlink(&file, &link)?;
        assert_eq!(member(&link, 2), Err(ErrorCode::CoreMissing));
        Ok(())
    }

    #[test]
    fn bounded_frames_leave_the_next_message_intact() -> io::Result<()> {
        for mut bytes in [&[][..], &[0, 0, 0], &[0; 4], &[0xff; 4], &[0, 0, 0, 2, 1]] {
            assert_eq!(receive(&mut bytes, 2), Err(ErrorCode::InvalidRequest));
        }
        let mut bytes = Vec::new();
        send(&mut bytes, b"\n\0")?;
        bytes.extend_from_slice(b"next");
        let mut reader = bytes.as_slice();
        assert_eq!(receive(&mut reader, 2), Ok(b"\n\0".to_vec()));
        assert_eq!(reader, b"next");
        Ok(())
    }

    #[test]
    fn rejected_delivery_does_not_read_any_executable() -> io::Result<()> {
        let mut start = StartCore {
            kernel: zephyr_kernel::KernelKind::SingBox,
            instance: std::num::NonZeroU64::MIN,
            build: [0; 32],
            delivery: [0; 32],
            startup: super::super::Startup::Delivered,
        };
        let mut bytes = Vec::new();
        send(&mut bytes, b"{}")?;
        bytes.extend_from_slice(b"unread");
        for expected in [ErrorCode::InvalidRequest, ErrorCode::PolicyDenied] {
            let mut reader = bytes.as_slice();
            assert_eq!(
                VerifiedInputs::receive_snapshot(&start, &mut reader).err(),
                Some(expected)
            );
            assert_eq!(reader, b"unread");
            start.delivery = Sha256::digest(b"{}").into();
        }
        Ok(())
    }
}
