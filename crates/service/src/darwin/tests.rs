use super::*;
use crate::session::Account;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};

struct Child(Arc<AtomicBool>);

impl Process for Child {
    fn pid(&self) -> u32 {
        42
    }

    fn running(&self) -> Result<bool, ErrorCode> {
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
    std::thread::scope(|scope| {
        let server = scope.spawn(move || {
            let session = Arc::<Account<Child>>::default().connect();
            serve(
                rx,
                session,
                || true,
                |request, copy| {
                    assert_eq!(request, start);
                    assert!(inputs.members().eq(copy.members()));
                    assert!(inputs.delivered() == copy.delivered());
                    assert!(inputs.startup() == copy.startup());
                    let running = Arc::clone(&flag);
                    Ok(move || {
                        running.store(true, Ordering::SeqCst);
                        Ok(Child(running))
                    })
                },
            )
        });
        exercise(tx, start, inputs, &live).map_err(|_client| ErrorCode::Internal)?;
        server
            .join()
            .map_err(|_panic| ErrorCode::Internal)?
            .map_err(|_frame| ErrorCode::Internal)?;
        assert!(!live.load(Ordering::SeqCst));
        Ok(())
    })
}

fn exercise(
    stream: UnixStream,
    start: &StartCore,
    inputs: &VerifiedInputs,
    live: &AtomicBool,
) -> Result<(), ClientError> {
    let mut client = Connection::handshake(stream)?;
    let prepare = Request::PrepareCore(start.clone());
    assert!(client.request(&prepare).is_err());
    assert_eq!(
        client.stage(&prepare, inputs)?,
        Response::Prepared(start.clone())
    );
    assert!(
        matches!(client.request(&Request::ConfirmCore { start: start.clone(), fallback: None })?, Response::Confirmed { start: accepted, .. } if &accepted == start)
    );
    assert!(!live.load(Ordering::SeqCst));
    assert!(
        matches!(client.request(&Request::StartCore(start.clone()))?, Response::Started { pid: 42, instance, .. } if instance == start.instance)
    );
    assert!(live.load(Ordering::SeqCst));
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
            || false,
            |_, _| Ok(|| Err(ErrorCode::Internal)),
        )
    });
    assert!(Connection::handshake(tx).is_err());
    server.join().map_err(|_panic| "worker")??;
    Ok(())
}

#[test]
fn truncated_snapshot_closes_the_session_before_staging() -> Result<(), Box<dyn std::error::Error>>
{
    let (mut tx, rx) = UnixStream::pair()?;
    let session = Arc::<Account<Child>>::default().connect();
    let server = std::thread::spawn(move || {
        serve(rx, session, || true, |_, _| Ok(|| Err(ErrorCode::Internal)))
    });
    tx.write_all(&protocol::encode(&Request::Hello {
        protocol: PROTOCOL_VERSION,
    })?)?;
    tx.write_all(&protocol::encode(&Request::PrepareCore(StartCore {
        kernel: zephyr_kernel::KernelKind::SingBox,
        instance: std::num::NonZeroU64::MIN,
        build: [0; 32],
        delivery: [0; 32],
        startup: protocol::Startup::Delivered,
    }))?)?;
    tx.write_all(&[0, 0, 0, 2, 1])?;
    tx.shutdown(std::net::Shutdown::Write)?;
    let mut reader = BufReader::new(tx);
    let mut reply = || -> Result<Response, FrameError> {
        protocol::decode_response(&protocol::read_frame(&mut reader)?.ok_or(FrameError::Malformed)?)
    };
    assert!(matches!(reply()?, Response::Hello { .. }));
    assert_eq!(
        reply()?,
        Response::Error {
            code: ErrorCode::InvalidRequest
        }
    );
    assert!(protocol::read_frame(&mut reader)?.is_none());
    server.join().map_err(|_panic| "worker")??;
    Ok(())
}
