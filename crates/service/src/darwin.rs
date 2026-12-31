//! Transport for an already authenticated Darwin host socket. The server
//! assigns the account from the peer, never from a field in the request.
use crate::{
    build::VerifiedInputs,
    client_error::ClientError,
    protocol::{self, ErrorCode, FrameError, Request, Response, StartCore, PROTOCOL_VERSION},
    session::{Process, Session},
    timeouts::{request_timeout, Deadline, REQUEST_TIMEOUT},
};
use rustix::{
    event::{poll, PollFd, PollFlags, Timespec},
    net::{recv, RecvFlags},
};
use std::{
    fs::File,
    io::{self, BufReader, Read, Write},
    os::unix::net::UnixStream,
    time::Duration,
};

mod authorize;
mod endpoint;
#[cfg(target_os = "macos")]
pub use endpoint::run;
mod lease;
#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
pub mod peer;
#[cfg(any(target_os = "macos", test))]
mod pf;
mod snapshot;
#[cfg(target_os = "macos")]
pub use snapshot::Hosted;
#[cfg(test)]
pub(crate) mod tests;

struct Socket {
    stream: UnixStream,
    deadline: Option<Deadline>,
}

impl Socket {
    fn new(stream: UnixStream) -> Self {
        Self {
            stream,
            deadline: Some(Deadline::after(REQUEST_TIMEOUT)),
        }
    }

    // Recompute on every partial operation: a trickle of bytes cannot
    // keep a transaction open past its original deadline.
    fn remaining(&self) -> io::Result<Option<Duration>> {
        self.deadline
            .map(|end| {
                end.wait_ms()
                    .map(|ms| Duration::from_millis(u64::from(ms)))
                    .ok_or_else(|| io::ErrorKind::TimedOut.into())
            })
            .transpose()
    }

    // The peer may already have shut down its write half. Wait for data
    // or EOF without changing socket options on a closing Darwin socket.
    fn wait_readable(&self) -> io::Result<()> {
        let timeout = self
            .remaining()?
            .map(Timespec::try_from)
            .transpose()
            .map_err(|_range| io::ErrorKind::InvalidInput)?;
        let mut wait = [PollFd::new(&self.stream, PollFlags::IN)];
        if poll(&mut wait, timeout.as_ref())? == 0 {
            return Err(io::ErrorKind::TimedOut.into());
        }
        Ok(())
    }
}

impl Read for Socket {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        self.wait_readable()?;
        let (count, _) = recv(&self.stream, buf, RecvFlags::DONTWAIT)?;
        Ok(count)
    }
}

impl Write for Socket {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.stream.set_write_timeout(self.remaining()?)?;
        self.stream.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.stream.flush()
    }
}

const fn prepares(request: &Request) -> bool {
    matches!(
        request,
        Request::PrepareCore(_) | Request::ReprepareRollback { .. }
    )
}

/// Serve only a socket whose peer was authorized for this account. Consume
/// the session so every error and EOF retires only this connection's child.
fn serve<P, F>(
    stream: UnixStream,
    mut session: Session<P>,
    uid: u32,
    authorized: impl Fn() -> bool + Send + Copy + 'static,
    mut prepare: impl FnMut(&StartCore, VerifiedInputs) -> Result<F, ErrorCode>,
) -> Result<(), FrameError>
where
    P: Process,
    F: FnOnce(File) -> Result<P, ErrorCode> + Send + 'static,
{
    let mut pipe = BufReader::new(Socket::new(stream));
    while !session.closed() {
        // No idle timeout between complete frames. The session independently
        // expires unconsumed tickets without expiring a healthy running core.
        // Requests cannot be pipelined: a buffered read would discard
        // ancillary data belonging to the next frame.
        if !pipe.buffer().is_empty() {
            return Err(FrameError::Malformed);
        }
        let Some(prefix) = lease::receive(pipe.get_ref()).map_err(FrameError::Io)? else {
            break;
        };
        pipe.get_mut().deadline = Some(Deadline::after(REQUEST_TIMEOUT));
        let line = protocol::read_frame(&mut pipe)?.ok_or(FrameError::Malformed)?;
        let request = protocol::decode_request(&line)?;
        let body = prepares(&request);
        if body != matches!(prefix, lease::Prefix::Prepare(_)) {
            return Err(FrameError::Malformed);
        }
        pipe.get_mut().deadline = Some(Deadline::after(request_timeout(&request)));
        if !authorized() {
            break;
        }
        let response = session.handle(request, |start| {
            let witness = lease::Witness::new(prefix, uid)?;
            let inputs = VerifiedInputs::receive_snapshot(start, &mut pipe)?;
            let launch = prepare(start, inputs)?;
            Ok(move || {
                if !authorized() {
                    return Err(ErrorCode::NotAuthorized);
                }
                witness.launch(launch)
            })
        });
        let reply = protocol::encode(&response).map_err(|_encode| FrameError::Malformed)?;
        pipe.get_mut().write_all(&reply).map_err(FrameError::Io)?;
        // Rejection may precede consumption of the binary body. Never parse
        // those bytes as a second command. Confirmation errors have no body
        // and must still allow a same-ticket rollback restage.
        if body && matches!(response, Response::Error { .. }) {
            break;
        }
        pipe.get_mut().deadline = None;
    }
    Ok(())
}

pub struct Connection {
    pipe: Option<BufReader<Socket>>,
}

fn transport(error: FrameError) -> ClientError {
    match error {
        FrameError::Io(io)
            if matches!(
                io.kind(),
                io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
            ) =>
        {
            ClientError::TimedOut { step: "exchange" }
        }
        other @ (FrameError::Io(_) | FrameError::TooLong | FrameError::Malformed) => {
            ClientError::Io(other.to_string())
        }
    }
}

impl Connection {
    /// The caller must authenticate the host before passing the socket.
    fn handshake(stream: UnixStream) -> Result<Self, ClientError> {
        let mut connection = Self {
            pipe: Some(BufReader::new(Socket::new(stream))),
        };
        match connection.request(&Request::Hello {
            protocol: PROTOCOL_VERSION,
        })? {
            Response::Hello {
                protocol: PROTOCOL_VERSION,
                ..
            } => Ok(connection),
            Response::Hello { protocol, .. } => Err(ClientError::Outdated { protocol }),
            Response::Prepared(_)
            | Response::Confirmed { .. }
            | Response::Started { .. }
            | Response::Stopped { .. }
            | Response::Status { .. }
            | Response::Guard { .. }
            | Response::Error { .. } => Err(ClientError::UntrustedServer),
        }
    }

    pub fn request(&mut self, request: &Request) -> Result<Response, ClientError> {
        self.exchange(request, None)
    }

    pub fn stage(
        &mut self,
        request: &Request,
        inputs: &VerifiedInputs,
        witness: File,
    ) -> Result<Response, ClientError> {
        self.exchange(request, Some((inputs, witness)))
    }

    fn exchange(
        &mut self,
        request: &Request,
        inputs: Option<(&VerifiedInputs, File)>,
    ) -> Result<Response, ClientError> {
        if prepares(request) != inputs.is_some() {
            return Err(ClientError::Service {
                code: ErrorCode::InvalidRequest,
            });
        }
        let mut pipe = self.pipe.take().ok_or(ClientError::NotRunning)?;
        let socket = pipe.get_mut();
        socket.deadline = Some(Deadline::after(request_timeout(request)));
        let line = protocol::encode(request).map_err(|_encode| transport(FrameError::Malformed))?;
        lease::send(socket, inputs.as_ref().map(|(_, file)| file))
            .map_err(|io| transport(FrameError::Io(io)))?;
        socket
            .write_all(&line)
            .map_err(|io| transport(FrameError::Io(io)))?;
        let body = inputs.is_some();
        if let Some((snapshot, witness)) = inputs {
            drop(witness);
            snapshot
                .send_snapshot(socket)
                .map_err(|io| transport(FrameError::Io(io)))?;
        }
        let frame = protocol::read_frame(&mut pipe)
            .map_err(transport)?
            .ok_or(ClientError::NotRunning)?;
        let reply = protocol::decode_response(&frame).map_err(transport)?;
        if !body || !matches!(reply, Response::Error { .. }) {
            self.pipe = Some(pipe);
        }
        match reply {
            Response::Error { code } => Err(ClientError::Service { code }),
            other @ (Response::Hello { .. }
            | Response::Prepared(_)
            | Response::Confirmed { .. }
            | Response::Started { .. }
            | Response::Stopped { .. }
            | Response::Guard { .. }
            | Response::Status { .. }) => Ok(other),
        }
    }
}
