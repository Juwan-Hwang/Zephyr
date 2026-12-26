use super::*;
use std::sync::atomic::{AtomicBool, Ordering};
use zephyr_kernel::KernelKind;

#[derive(Default)]
struct Handle {
    running: AtomicBool,
    refuse_stop: AtomicBool,
    refuse_duplicate: AtomicBool,
}

impl Process for Arc<Handle> {
    fn pid(&self) -> u32 {
        42
    }
    fn running(&self) -> Result<bool, ErrorCode> {
        Ok(self.running.load(Ordering::SeqCst))
    }
    fn stop_and_wait(&self) -> Result<(), ErrorCode> {
        if self.refuse_stop.load(Ordering::SeqCst) {
            return Err(ErrorCode::Internal);
        }
        self.running.store(false, Ordering::SeqCst);
        Ok(())
    }
    fn duplicate_for_client(&self) -> Result<u64, ErrorCode> {
        if self.refuse_duplicate.load(Ordering::SeqCst) {
            return Err(ErrorCode::LaunchFailed);
        }
        Ok(17)
    }
}

type Client = Session<Arc<Handle>>;
fn send(client: &mut Client, request: Request, handle: &Arc<Handle>) -> Response {
    client.handle(request, |_| {
        Ok(|| {
            handle.running.store(true, Ordering::SeqCst);
            Ok(Arc::clone(handle))
        })
    })
}
fn open(account: &Arc<Account<Arc<Handle>>>) -> Client {
    let mut client = account.connect();
    assert!(matches!(
        send(
            &mut client,
            Request::Hello {
                protocol: PROTOCOL_VERSION
            },
            &Arc::default()
        ),
        Response::Hello { .. }
    ));
    client
}
fn start(instance: NonZeroU64) -> Request {
    Request::StartCore(StartCore {
        kernel: KernelKind::SingBox,
        instance,
        build: [1; 32],
        delivery: [2; 32],
    })
}
const FIRST: NonZeroU64 = NonZeroU64::MIN;
const SECOND: NonZeroU64 = NonZeroU64::MAX;

#[test]
fn hello_is_required_exactly_once_and_old_versions_close() {
    let account = Arc::<Account<Arc<Handle>>>::default();
    let handle = Arc::default();
    for request in [
        start(FIRST),
        Request::Status {},
        Request::StopCore { instance: FIRST },
        Request::Hello { protocol: 1 },
    ] {
        let mut client = account.connect();
        let reply = send(&mut client, request.clone(), &handle);
        assert!(client.closed());
        if matches!(request, Request::Hello { .. }) {
            assert!(matches!(
                reply,
                Response::Hello {
                    protocol: PROTOCOL_VERSION,
                    ..
                }
            ));
        } else {
            assert_eq!(
                reply,
                Response::Error {
                    code: ErrorCode::ProtocolMismatch
                }
            );
        }
        assert!(matches!(
            send(&mut client, start(FIRST), &handle),
            Response::Error { .. }
        ));
    }
    let mut client = open(&account);
    assert!(matches!(
        send(
            &mut client,
            Request::Hello {
                protocol: PROTOCOL_VERSION
            },
            &handle
        ),
        Response::Error { .. }
    ));
    assert!(client.closed());
    assert_eq!(handle.running(), Ok(false));
}

#[test]
fn a_different_connection_cannot_inspect_stop_replace_or_reap_a_live_core() {
    let account = Arc::default();
    let mut owner = open(&account);
    let mut other = open(&account);
    let handle = Arc::default();
    assert!(matches!(
        send(&mut owner, start(FIRST), &handle),
        Response::Started {
            instance: FIRST,
            ..
        }
    ));
    assert_eq!(
        send(&mut other, Request::Status {}, &handle),
        Response::Status { running: None }
    );
    assert_eq!(
        send(&mut other, Request::StopCore { instance: FIRST }, &handle),
        Response::Error {
            code: ErrorCode::InvalidRequest
        }
    );
    assert_eq!(
        send(&mut other, start(FIRST), &handle),
        Response::Error {
            code: ErrorCode::Occupied
        }
    );
    drop(other);
    assert_eq!(handle.running(), Ok(true));
    drop(owner);
    assert_eq!(handle.running(), Ok(false));
}

#[test]
fn reusing_pid_and_instance_on_another_pipe_does_not_transfer_ownership() {
    let account = Arc::default();
    let mut first = open(&account);
    let mut second = open(&account);
    let old = Arc::default();
    let new = Arc::default();
    assert!(matches!(
        send(&mut first, start(FIRST), &old),
        Response::Started { .. }
    ));
    old.running.store(false, Ordering::SeqCst);
    assert!(matches!(
        send(&mut second, start(FIRST), &new),
        Response::Started { .. }
    ));
    drop(first);
    assert_eq!(new.running(), Ok(true));
    assert!(matches!(
        send(&mut second, Request::StopCore { instance: FIRST }, &new),
        Response::Stopped {
            was_running: true,
            ..
        }
    ));
    assert!(matches!(
        send(&mut second, start(FIRST), &new),
        Response::Error { .. }
    ));
    assert!(matches!(
        send(&mut second, start(SECOND), &new),
        Response::Started { .. }
    ));
    assert!(matches!(
        send(&mut second, Request::StopCore { instance: FIRST }, &new),
        Response::Error { .. }
    ));
    assert_eq!(new.running(), Ok(true));
}

#[test]
fn failed_disconnect_retains_handle_and_failed_duplication_reaps_the_child() {
    let account = Arc::default();
    let mut client = open(&account);
    let handle = Arc::<Handle>::default();
    handle.refuse_stop.store(true, Ordering::SeqCst);
    assert!(matches!(
        send(&mut client, start(FIRST), &handle),
        Response::Started { .. }
    ));
    drop(client);
    let mut next = open(&account);
    assert_eq!(
        send(&mut next, start(FIRST), &handle),
        Response::Error {
            code: ErrorCode::Occupied
        }
    );
    handle.refuse_stop.store(false, Ordering::SeqCst);
    assert_eq!(account.stop_all(), Ok(true));
    handle.refuse_duplicate.store(true, Ordering::SeqCst);
    assert_eq!(
        send(&mut next, start(SECOND), &handle),
        Response::Error {
            code: ErrorCode::LaunchFailed
        }
    );
    assert_eq!(handle.running(), Ok(false));
}

#[test]
fn installer_stop_during_preparation_prevents_admission() {
    let account = Arc::default();
    let mut client = open(&account);
    let response = client.handle(start(FIRST), |_| {
        assert_eq!(account.stop_all(), Ok(false));
        Ok(|| Err(ErrorCode::Internal))
    });
    assert_eq!(
        response,
        Response::Error {
            code: ErrorCode::Occupied
        }
    );
}

#[test]
fn a_completed_competing_start_and_exit_still_invalidate_preparation() {
    let account = Arc::default();
    let mut client = open(&account);
    let response = client.handle(start(FIRST), |_| {
        let mut competing = open(&account);
        assert!(matches!(
            send(&mut competing, start(FIRST), &Arc::default()),
            Response::Started { .. }
        ));
        drop(competing);
        Ok(|| Err(ErrorCode::Internal))
    });
    assert_eq!(
        response,
        Response::Error {
            code: ErrorCode::Occupied
        }
    );
}
