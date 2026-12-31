use super::*;
use crate::session::Account;
use std::os::unix::fs::MetadataExt as _;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};

struct Child(Arc<AtomicBool>, File);

impl Process for Child {
    fn pid(&self) -> u32 {
        42
    }

    fn running(&self) -> Result<bool, ErrorCode> {
        assert!(self.1.metadata().is_ok());
        Ok(self.0.load(Ordering::SeqCst))
    }

    fn stop_and_wait(&self) -> Result<(), ErrorCode> {
        self.0.store(false, Ordering::SeqCst);
        Ok(())
    }

    fn duplicate_for_client(&self) -> Result<u64, ErrorCode> {
        Ok(17)
    }
}

pub(crate) fn round_trip(start: &StartCore, inputs: &VerifiedInputs) -> Result<(), ErrorCode> {
    let (tx, rx) = UnixStream::pair().map_err(|_io| ErrorCode::Internal)?;
    let live = Arc::<AtomicBool>::default();
    let flag = Arc::clone(&live);
    let primary = tempfile::NamedTempFile::new().map_err(|_io| ErrorCode::Internal)?;
    let uid = primary
        .as_file()
        .metadata()
        .map_err(|_io| ErrorCode::Internal)?
        .uid();
    std::thread::scope(|scope| {
        let server = scope.spawn(move || {
            let session = Arc::<Account<Child>>::default().connect();
            serve(
                rx,
                session,
                uid,
                || true,
                |request, copy| {
                    assert_eq!(request, start);
                    assert!(inputs.members().eq(copy.members()));
                    assert!(inputs.delivered() == copy.delivered());
                    assert!(inputs.startup() == copy.startup());
                    snapshot::check_staging(&copy)?;
                    let running = Arc::clone(&flag);
                    Ok(move |lease| {
                        running.store(true, Ordering::SeqCst);
                        Ok(Child(running, lease))
                    })
                },
            )
        });
        exercise(tx, start, inputs, &live, &primary).map_err(|_client| ErrorCode::Internal)?;
        server
            .join()
            .map_err(|_panic| ErrorCode::Internal)?
            .map_err(|_frame| ErrorCode::Internal)?;
        assert!(!live.load(Ordering::SeqCst));
        assert!(primary.as_file().try_lock().is_ok());
        Ok(())
    })
}

fn exercise(
    stream: UnixStream,
    start: &StartCore,
    inputs: &VerifiedInputs,
    live: &AtomicBool,
    primary: &tempfile::NamedTempFile,
) -> Result<(), ClientError> {
    let mut client = Connection::handshake(stream)?;
    let prepare = Request::PrepareCore(start.clone());
    assert!(client.request(&prepare).is_err());
    let witness = File::open(primary.path()).map_err(|_io| ClientError::AccessDenied)?;
    assert!(primary.as_file().try_lock().is_ok());
    assert_eq!(
        client.stage(&prepare, inputs, witness)?,
        Response::Prepared(start.clone())
    );
    assert!(
        matches!(client.request(&Request::ConfirmCore { start: start.clone(), fallback: None })?, Response::Confirmed { start: accepted, .. } if &accepted == start)
    );
    assert!(!live.load(Ordering::SeqCst));
    assert!(primary.as_file().unlock().is_ok());
    assert!(
        matches!(client.request(&Request::StartCore(start.clone()))?, Response::Started { pid: 42, instance, .. } if instance == start.instance)
    );
    assert!(live.load(Ordering::SeqCst));
    assert!(matches!(
        primary.as_file().try_lock(),
        Err(std::fs::TryLockError::WouldBlock)
    ));
    Ok(())
}

#[test]
fn revoked_desktop_is_disconnected_before_dispatch() -> Result<(), Box<dyn std::error::Error>> {
    let (tx, rx) = UnixStream::pair()?;
    let session = Arc::<Account<Child>>::default().connect();
    let server = std::thread::spawn(move || {
        serve(
            rx,
            session,
            1,
            || false,
            |_, _| Ok(|_| Err(ErrorCode::Internal)),
        )
    });
    assert!(Connection::handshake(tx).is_err());
    server.join().map_err(|_panic| "worker")??;
    Ok(())
}

#[test]
fn truncated_snapshot_closes_the_session_before_staging() -> Result<(), Box<dyn std::error::Error>>
{
    let (tx, rx) = UnixStream::pair()?;
    let file = tempfile::NamedTempFile::new()?;
    let uid = file.as_file().metadata()?.uid();
    let session = Arc::<Account<Child>>::default().connect();
    let server = std::thread::spawn(move || {
        serve(
            rx,
            session,
            uid,
            || true,
            |_, _| Ok(|_| Err(ErrorCode::Internal)),
        )
    });
    let mut client = Connection::handshake(tx)?;
    let mut reader = client.pipe.take().ok_or("missing connection")?;
    let tx = reader.get_mut();
    lease::send(tx, Some(&File::open(file.path())?))?;
    tx.write_all(&protocol::encode(&Request::PrepareCore(StartCore {
        kernel: zephyr_kernel::KernelKind::SingBox,
        instance: std::num::NonZeroU64::MIN,
        build: [0; 32],
        delivery: [0; 32],
        startup: protocol::Startup::Delivered,
    }))?)?;
    tx.write_all(&[0, 0, 0, 2, 1])?;
    tx.stream.shutdown(std::net::Shutdown::Write)?;
    let reply = protocol::read_frame(&mut reader)?.ok_or(FrameError::Malformed)?;
    assert_eq!(
        protocol::decode_response(&reply)?,
        Response::Error {
            code: ErrorCode::InvalidRequest
        }
    );
    assert!(protocol::read_frame(&mut reader)?.is_none());
    server.join().map_err(|_panic| "worker")??;
    Ok(())
}
