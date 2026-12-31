//! One bounded listener per authorized GUI process. The bootstrap command
//! cannot choose a socket name, a filesystem root, or a kernel to execute.
use std::{
    ffi::OsString,
    fs::{self, Permissions},
    io,
    net::Shutdown,
    os::unix::{
        fs::{MetadataExt as _, PermissionsExt as _},
        net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    thread::{self, JoinHandle},
    time::Duration,
};

fn grant(mut args: impl Iterator<Item = OsString>) -> Option<(u32, u32, u64)> {
    if args.next()? != "run" {
        return None;
    }
    let uid = args.next()?.to_str()?.parse::<u32>().ok()?;
    let pid = args.next()?.to_str()?.parse::<u32>().ok()?;
    let started = args.next()?.to_str()?.parse::<u64>().ok()?;
    (args.next().is_none() && uid != 0 && pid > 1 && started != 0).then_some((uid, pid, started))
}

struct Endpoint {
    path: PathBuf,
    listener: UnixListener,
    sessions: Vec<(UnixStream, JoinHandle<()>)>,
}

impl Drop for Endpoint {
    fn drop(&mut self) {
        for (stream, _) in &self.sessions {
            let _closed = stream.shutdown(Shutdown::Both);
        }
        for (_, worker) in self.sessions.drain(..) {
            let _done = worker.join();
        }
        let _removed = fs::remove_file(&self.path);
    }
}

impl Endpoint {
    fn bind(path: &Path, owner: u32, client: u32) -> io::Result<Self> {
        let parent = path
            .parent()
            .ok_or(io::ErrorKind::InvalidInput)?
            .symlink_metadata()?;
        if !parent.is_dir() || parent.uid() != owner || parent.mode() & 0o022 != 0 {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        // Never remove a preexisting endpoint, even on a second authorization.
        let bound = Self {
            listener: UnixListener::bind(path)?,
            path: path.to_owned(),
            sessions: Vec::new(),
        };
        bound.listener.set_nonblocking(true)?;
        // Only the parent owner can replace the entry. Socket permissions
        // restrict access by user; kernel peer credentials further bind PID.
        fs::set_permissions(path, Permissions::from_mode(0o600))?;
        if owner != client {
            std::os::unix::fs::chown(path, Some(client), None)?;
        }
        Ok(bound)
    }

    fn listen(
        &mut self,
        current: impl Fn() -> bool,
        accepts: impl Fn(&UnixStream) -> bool,
        serve: impl Fn(UnixStream) + Send + Clone + 'static,
    ) -> io::Result<()> {
        // Active, target, rollback, plus one reconnect. Reap finished workers
        // even during idle periods to release the watchdog's socket copies.
        const MAX_SESSIONS: usize = 4;
        while current() {
            self.sessions.retain(|(_, worker)| !worker.is_finished());
            match self.listener.accept() {
                Ok((stream, _)) if self.sessions.len() < MAX_SESSIONS && accepts(&stream) => {
                    stream.set_nonblocking(false)?;
                    let watcher = stream.try_clone()?;
                    let handle = serve.clone();
                    let worker = thread::Builder::new().spawn(move || handle(stream))?;
                    self.sessions.push((watcher, worker));
                }
                Ok(_) => {}
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(25));
                }
                Err(err)
                    if matches!(
                        err.kind(),
                        io::ErrorKind::Interrupted | io::ErrorKind::ConnectionAborted
                    ) => {}
                Err(err) => return Err(err),
            }
        }
        Ok(())
    }
}

fn connect(path: &Path) -> io::Result<UnixStream> {
    use rustix::{
        event::{poll, PollFd, PollFlags, Timespec},
        io::Errno,
        net::{self, AddressFamily, SocketAddrUnix, SocketType},
    };
    let address = SocketAddrUnix::new(path)?;
    let stream = UnixStream::from(net::socket(AddressFamily::UNIX, SocketType::STREAM, None)?);
    rustix::io::fcntl_setfd(&stream, rustix::io::FdFlags::CLOEXEC)?;
    stream.set_nonblocking(true)?;
    match net::connect(&stream, &address) {
        Ok(()) => {}
        Err(Errno::INPROGRESS) => {
            let mut ready = [PollFd::new(&stream, PollFlags::OUT)];
            let timeout = Timespec::try_from(crate::timeouts::CONNECT_TIMEOUT)
                .map_err(|_range| io::ErrorKind::InvalidInput)?;
            if poll(&mut ready, Some(&timeout))? == 0 {
                return Err(io::ErrorKind::TimedOut.into());
            }
            net::sockopt::socket_error(&stream)??;
        }
        Err(err) => return Err(err.into()),
    }
    stream.set_nonblocking(false)?;
    Ok(stream)
}

#[cfg(target_os = "macos")]
impl super::peer::Desktop {
    fn path(self) -> PathBuf {
        Path::new("/private/var/run").join(format!(
            "zephyr-{}-{}-{}.sock",
            self.uid, self.pid, self.started
        ))
    }

    pub fn connect(self) -> Result<super::Connection, super::ClientError> {
        use super::ClientError;
        if self.pid != std::process::id() || !self.current() {
            return Err(ClientError::AccessDenied);
        }
        let stream = connect(&self.path()).map_err(|err| {
            if matches!(
                err.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
            ) {
                ClientError::NotRunning
            } else if matches!(
                err.kind(),
                io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
            ) {
                ClientError::TimedOut { step: "connect" }
            } else {
                ClientError::UntrustedServer
            }
        })?;
        super::Connection::authenticate(stream)
    }
}

#[cfg(target_os = "macos")]
pub fn run(args: impl Iterator<Item = OsString>) -> io::Result<()> {
    use crate::session::Account;
    use std::sync::Arc;
    if !super::peer::elevated() {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    let (uid, pid, started) = grant(args).ok_or(io::ErrorKind::InvalidInput)?;
    let desktop =
        super::peer::Desktop::verified(uid, pid, started).ok_or(io::ErrorKind::PermissionDenied)?;
    let account = Arc::<Account<super::Hosted>>::default();
    let service = Arc::clone(&account);
    let mut endpoint = Endpoint::bind(&desktop.path(), 0, uid)?;
    let result = endpoint.listen(
        || {
            account.reap_idle();
            desktop.current()
        },
        |stream| desktop.accepts(stream),
        move |stream| {
            let _closed = desktop.serve_host(stream, service.connect());
        },
    );
    drop(endpoint);
    account.stop_all().map_err(|_code| io::ErrorKind::Other)?;
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::Read as _,
        sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        },
    };

    #[test]
    fn bootstrap_accepts_only_the_authorized_process_tuple() {
        let parse = |line: &str| grant(line.split_ascii_whitespace().map(OsString::from));
        assert_eq!(parse("run 501 42 100"), Some((501, 42, 100)));
        for line in [
            "run 0 42 100",
            "run 501 1 100",
            "run 501 42 0",
            "run 501 42",
            "run 501 42 100 /other",
            "start 501 42 100",
        ] {
            assert_eq!(parse(line), None);
        }
    }

    #[test]
    fn desktop_exit_interrupts_idle_workers_and_removes_only_owned_socket() -> io::Result<()> {
        let root = tempfile::Builder::new()
            .permissions(Permissions::from_mode(0o700))
            .tempdir()?;
        let path = root.path().join("host");
        let uid = root.path().metadata()?.uid();
        assert!(Endpoint::bind(&path, uid ^ 1, uid).is_err());
        let mut endpoint = Endpoint::bind(&path, uid, uid)?;
        assert_eq!(path.metadata()?.mode() & 0o7777, 0o600);
        assert!(Endpoint::bind(&path, uid, uid).is_err());
        let mut client = connect(&path)?;
        client.set_read_timeout(Some(Duration::from_secs(2)))?;
        let live = Arc::new(AtomicBool::new(true));
        let revoke = Arc::clone(&live);
        endpoint.listen(
            || live.load(Ordering::SeqCst),
            |_| true,
            move |mut stream| {
                revoke.store(false, Ordering::SeqCst);
                let _closed = stream.read(&mut [0]);
            },
        )?;
        drop(endpoint);
        assert_eq!(client.read(&mut [0])?, 0);
        assert!(!path.try_exists()?);
        Ok(())
    }
}
