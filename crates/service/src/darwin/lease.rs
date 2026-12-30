//! A one-byte prefix precedes each Darwin request. Only preparation carries
//! a descriptor. Never open a desktop-owned path as the privileged user.
use super::{ErrorCode, Socket};
use rustix::{
    event::{poll, PollFd, PollFlags, Timespec},
    fs::{fcntl_getfl, OFlags},
    io::{fcntl_setfd, FdFlags},
    net::{
        recvmsg, sendmsg, RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, ReturnFlags,
        SendAncillaryBuffer, SendAncillaryMessage, SendFlags,
    },
};
use std::{
    fs::File,
    io::{self, IoSlice, IoSliceMut},
    mem::MaybeUninit,
    os::{fd::AsFd as _, unix::fs::MetadataExt as _},
    sync::Mutex,
};

// Darwin has no MSG_CMSG_CLOEXEC. Serialize descriptor receipt up to
// FD_CLOEXEC with the actual spawn, never with a blocking socket read.
static EXEC: Mutex<()> = Mutex::new(());

pub(super) fn send(socket: &Socket, file: Option<&File>) -> io::Result<()> {
    socket.stream.set_write_timeout(socket.remaining()?)?;
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
    let descriptors;
    let mut control = SendAncillaryBuffer::new(&mut space);
    if let Some(primary) = file {
        descriptors = [primary.as_fd()];
        if !control.push(SendAncillaryMessage::ScmRights(&descriptors)) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
    }
    let prefix = [u8::from(file.is_some())];
    if sendmsg(
        &socket.stream,
        &[IoSlice::new(&prefix)],
        &mut control,
        SendFlags::empty(),
    )? != 1
    {
        return Err(io::ErrorKind::WriteZero.into());
    }
    Ok(())
}

pub(super) enum Prefix {
    Control,
    Prepare(File),
}

pub(super) fn receive(socket: &Socket) -> io::Result<Option<Prefix>> {
    let timeout = socket
        .remaining()?
        .map(Timespec::try_from)
        .transpose()
        .map_err(|_range| io::ErrorKind::InvalidInput)?;
    let mut wait = [PollFd::new(&socket.stream, PollFlags::IN)];
    if poll(&mut wait, timeout.as_ref())? == 0 {
        return Err(io::ErrorKind::TimedOut.into());
    }
    let guard = EXEC.lock().map_err(|_lock| io::ErrorKind::Interrupted)?;
    let mut tag = [0];
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(2))];
    let mut control = RecvAncillaryBuffer::new(&mut space);
    let message = recvmsg(
        &socket.stream,
        &mut [IoSliceMut::new(&mut tag)],
        &mut control,
        RecvFlags::DONTWAIT,
    )?;
    if message
        .flags
        .intersects(ReturnFlags::CTRUNC | ReturnFlags::TRUNC)
    {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut primary = None;
    for entry in control.drain() {
        let RecvAncillaryMessage::ScmRights(mut files) = entry else {
            return Err(io::ErrorKind::InvalidData.into());
        };
        let fd = files.next().ok_or(io::ErrorKind::InvalidData)?;
        if primary.is_some() || files.next().is_some() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        fcntl_setfd(&fd, FdFlags::CLOEXEC)?;
        primary = Some(File::from(fd));
    }
    drop(guard);
    match (message.bytes, tag, primary) {
        (0, _, None) => Ok(None),
        (1, [0], None) => Ok(Some(Prefix::Control)),
        (1, [1], Some(file)) => Ok(Some(Prefix::Prepare(file))),
        _ => Err(io::ErrorKind::InvalidData.into()),
    }
}

fn validate(file: &File, uid: u32) -> Result<(), ErrorCode> {
    let meta = file.metadata().map_err(|_io| ErrorCode::InvalidRequest)?;
    let flags = fcntl_getfl(file).map_err(|_io| ErrorCode::InvalidRequest)?;
    if !meta.is_file()
        || meta.uid() != uid
        || meta.nlink() != 1
        || meta.len() != 0
        || meta.mode() & 0o7777 != 0o600
        || flags & OFlags::ACCMODE != OFlags::RDONLY
    {
        return Err(ErrorCode::PolicyDenied);
    }
    Ok(())
}

pub(super) struct Witness(File, u32);

impl Witness {
    pub(super) fn new(prefix: Prefix, uid: u32) -> Result<Self, ErrorCode> {
        let Prefix::Prepare(file) = prefix else {
            return Err(ErrorCode::InvalidRequest);
        };
        validate(&file, uid)?;
        Ok(Self(file, uid))
    }

    pub(super) fn launch<P>(
        self,
        spawn: impl FnOnce(File) -> Result<P, ErrorCode>,
    ) -> Result<P, ErrorCode> {
        let guard = EXEC.lock().map_err(|_lock| ErrorCode::Internal)?;
        self.0.try_lock().map_err(|_busy| ErrorCode::Occupied)?;
        if let Err(code) = validate(&self.0, self.1) {
            // No transfer yet. Release synchronously even on filesystems
            // where the final close is processed asynchronously.
            self.0.unlock().map_err(|_io| ErrorCode::Internal)?;
            return Err(code);
        }
        let result = spawn(self.0);
        drop(guard);
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reject_writable_foreign_busy_and_changed_witnesses() -> io::Result<()> {
        let primary = tempfile::NamedTempFile::new()?;
        let file = primary.as_file();
        let uid = file.metadata()?.uid();
        let read = || File::open(primary.path()).map(Prefix::Prepare);
        assert!(matches!(
            Witness::new(Prefix::Prepare(file.try_clone()?), uid),
            Err(ErrorCode::PolicyDenied)
        ));
        assert!(matches!(
            Witness::new(read()?, uid ^ 1),
            Err(ErrorCode::PolicyDenied)
        ));
        file.lock()?;
        let busy = Witness::new(read()?, uid).map_err(|_code| io::ErrorKind::InvalidData)?;
        assert_eq!(busy.launch(|_| Ok(())), Err(ErrorCode::Occupied));
        file.unlock()?;
        let changed = Witness::new(read()?, uid).map_err(|_code| io::ErrorKind::InvalidData)?;
        file.set_len(1)?;
        assert_eq!(changed.launch(|_| Ok(())), Err(ErrorCode::PolicyDenied));
        assert!(file.try_lock().is_ok());
        Ok(())
    }

    #[test]
    fn multiple_descriptors_never_authorize_one_preparation() -> io::Result<()> {
        let (tx, rx) = std::os::unix::net::UnixStream::pair()?;
        let file = tempfile::tempfile()?;
        let files = [file.as_fd(), file.as_fd()];
        let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(2))];
        let mut control = SendAncillaryBuffer::new(&mut space);
        assert!(control.push(SendAncillaryMessage::ScmRights(&files)));
        sendmsg(&tx, &[IoSlice::new(&[1])], &mut control, SendFlags::empty())?;
        assert!(
            matches!(receive(&Socket::new(rx)), Err(err) if err.kind() == io::ErrorKind::InvalidData)
        );
        Ok(())
    }
}
