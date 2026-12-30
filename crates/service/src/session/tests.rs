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
        let staged = Arc::clone(handle);
        Ok(move || {
            staged.running.store(true, Ordering::SeqCst);
            Ok(staged)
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
fn start(instance: NonZeroU64) -> StartCore {
    StartCore {
        kernel: KernelKind::SingBox,
        instance,
        build: [1; 32],
        delivery: [2; 32],
    }
}
fn launch(client: &mut Client, instance: NonZeroU64, handle: &Arc<Handle>) -> Response {
    let request = start(instance);
    let reply = send(client, Request::PrepareCore(request.clone()), handle);
    if reply == Response::Prepared(request.clone()) {
        send(client, Request::StartCore(request), &Arc::default())
    } else {
        reply
    }
}
const FIRST: NonZeroU64 = NonZeroU64::MIN;
const SECOND: NonZeroU64 = NonZeroU64::MAX;

#[test]
fn hello_is_required_exactly_once_and_old_versions_close() {
    let account = Arc::<Account<Arc<Handle>>>::default();
    let handle = Arc::default();
    for request in [
        Request::PrepareCore(start(FIRST)),
        Request::StartCore(start(FIRST)),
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
            launch(&mut client, FIRST, &handle),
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
        launch(&mut owner, FIRST, &handle),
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
        launch(&mut other, FIRST, &handle),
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
        launch(&mut first, FIRST, &old),
        Response::Started { .. }
    ));
    old.running.store(false, Ordering::SeqCst);
    assert!(matches!(
        launch(&mut second, FIRST, &new),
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
        launch(&mut second, FIRST, &new),
        Response::Error { .. }
    ));
    assert!(matches!(
        launch(&mut second, SECOND, &new),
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
        launch(&mut client, FIRST, &handle),
        Response::Started { .. }
    ));
    drop(client);
    let mut next = open(&account);
    assert_eq!(
        launch(&mut next, FIRST, &handle),
        Response::Error {
            code: ErrorCode::Occupied
        }
    );
    handle.refuse_stop.store(false, Ordering::SeqCst);
    assert_eq!(account.stop_all(), Ok(true));
    assert_eq!(
        send(&mut next, Request::StartCore(start(FIRST)), &handle),
        Response::Error {
            code: ErrorCode::InvalidRequest
        }
    );
    handle.refuse_duplicate.store(true, Ordering::SeqCst);
    assert_eq!(
        launch(&mut next, SECOND, &handle),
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
    let response = client.handle(Request::PrepareCore(start(FIRST)), |_| {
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
    let response = client.handle(Request::PrepareCore(start(FIRST)), |_| {
        let mut competing = open(&account);
        assert!(matches!(
            launch(&mut competing, FIRST, &Arc::default()),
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

#[test]
fn an_idle_pipe_releases_the_snapshot_without_another_request() -> Result<(), ErrorCode> {
    use std::sync::mpsc::{channel, RecvTimeoutError};
    let (held, released) = channel::<()>();
    let consume = expiring(held, Duration::ZERO)?;
    assert_eq!(
        released.recv_timeout(Duration::from_secs(5)),
        Err(RecvTimeoutError::Disconnected)
    );
    assert!(matches!(consume(), Err(ErrorCode::Occupied)));
    Ok(())
}

#[test]
fn denial_and_cancellation_never_stop_the_previous_pipe() {
    let account = Arc::default();
    let old = Arc::default();
    let new = Arc::default();
    let mut owner = open(&account);
    assert!(matches!(
        launch(&mut owner, FIRST, &old),
        Response::Started { .. }
    ));
    assert_eq!(
        send(&mut owner, Request::PrepareCore(start(SECOND)), &new),
        Response::Error {
            code: ErrorCode::Occupied
        }
    );
    let mut client = open(&account);
    let denied = client.handle(Request::PrepareCore(start(FIRST)), |_| {
        Err::<fn() -> Result<Arc<Handle>, ErrorCode>, _>(ErrorCode::NotAdmin)
    });
    assert_eq!(
        denied,
        Response::Error {
            code: ErrorCode::NotAdmin
        }
    );
    assert_eq!(
        send(&mut client, Request::PrepareCore(start(SECOND)), &new),
        Response::Prepared(start(SECOND))
    );
    assert_eq!(Arc::strong_count(&new), 2);
    drop(client);
    assert_eq!(Arc::strong_count(&new), 1);
    assert_eq!(old.running(), Ok(true));
    assert_eq!(new.running(), Ok(false));
}

#[test]
fn only_the_preparing_pipe_can_consume_its_snapshot_after_the_old_exit() {
    let account = Arc::default();
    let old = Arc::default();
    let new = Arc::default();
    let mut owner = open(&account);
    let mut client = open(&account);
    assert!(matches!(
        launch(&mut owner, FIRST, &old),
        Response::Started { .. }
    ));
    assert_eq!(
        send(&mut client, Request::PrepareCore(start(SECOND)), &new),
        Response::Prepared(start(SECOND))
    );
    assert_eq!(old.running(), Ok(true));
    assert_eq!(new.running(), Ok(false));
    assert_eq!(
        send(&mut owner, Request::StopCore { instance: FIRST }, &old),
        Response::Stopped {
            instance: FIRST,
            was_running: true
        }
    );
    let commit = Request::StartCore(start(SECOND));
    assert_eq!(
        send(&mut owner, commit.clone(), &old),
        Response::Error {
            code: ErrorCode::InvalidRequest
        }
    );
    assert!(matches!(
        send(&mut client, commit.clone(), &old),
        Response::Started { .. }
    ));
    assert_eq!(
        send(&mut client, commit, &old),
        Response::Error {
            code: ErrorCode::InvalidRequest
        }
    );
    assert_eq!(old.running(), Ok(false));
    assert_eq!(new.running(), Ok(true));
}

#[test]
fn stale_expired_or_changed_snapshots_cannot_launch_or_retry() {
    let account = Arc::default();
    let handle = Arc::default();
    for case in 0..6 {
        let mut client = open(&account);
        let mut changed = start(FIRST);
        assert_eq!(
            send(&mut client, Request::PrepareCore(changed.clone()), &handle),
            Response::Prepared(changed.clone())
        );
        match case {
            0 => changed.kernel = KernelKind::Mihomo,
            1 => changed.instance = SECOND,
            2 => changed.build = [3; 32],
            3 => changed.delivery = [4; 32],
            4 => assert_eq!(account.stop_all(), Ok(false)),
            _ => {
                if let Some(prepared) = &mut client.prepared {
                    prepared.created -= PREPARED_TTL;
                }
            }
        }
        assert!(matches!(
            send(&mut client, Request::StartCore(changed), &handle),
            Response::Error { .. }
        ));
        assert_eq!(
            send(&mut client, Request::StartCore(start(FIRST)), &handle),
            Response::Error {
                code: ErrorCode::InvalidRequest
            }
        );
        assert_eq!(handle.running(), Ok(false));
    }
}
