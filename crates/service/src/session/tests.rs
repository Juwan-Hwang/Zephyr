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
        startup: crate::protocol::Startup::Delivered,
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
fn only_the_running_owner_can_idle_without_a_deadline() {
    let account = Arc::default();
    let mut owner = open(&account);
    let handle = Arc::default();
    let request = start(FIRST);
    assert!(owner.idle_timeout().is_some());
    assert!(matches!(
        send(&mut owner, Request::PrepareCore(request.clone()), &handle),
        Response::Prepared(_)
    ));
    assert_eq!(owner.idle_timeout(), Some(PREPARED_TTL));
    assert!(matches!(
        send(&mut owner, Request::StartCore(request), &handle),
        Response::Started { .. }
    ));
    assert_eq!(owner.idle_timeout(), None);
    assert!(open(&account).idle_timeout().is_some());
    assert!(matches!(
        send(&mut owner, Request::StopCore { instance: FIRST }, &handle),
        Response::Stopped { .. }
    ));
    assert!(owner.idle_timeout().is_some());
}

#[test]
fn guard_requires_a_live_owner_to_attach_and_never_assumes_support() {
    let account = Arc::default();
    for (action, code) in [
        (GuardAction::Attach { index: 42 }, ErrorCode::InvalidRequest),
        (GuardAction::Arm, ErrorCode::PolicyDenied),
        (GuardAction::Verify, ErrorCode::PolicyDenied),
        (GuardAction::Release, ErrorCode::PolicyDenied),
    ] {
        let mut client = open(&account);
        assert_eq!(
            send(&mut client, Request::Guard { action }, &Arc::default()),
            Response::Error { code }
        );
    }
}

#[test]
fn idle_reap_skips_busy_slots_and_releases_only_exited_children() -> Result<(), ErrorCode> {
    let account = Arc::default();
    let mut owner = open(&account);
    let handle = Arc::default();
    assert!(matches!(
        launch(&mut owner, FIRST, &handle),
        Response::Started { .. }
    ));
    account.reap_idle();
    let busy = account.lock()?;
    handle.running.store(false, Ordering::SeqCst);
    account.reap_idle();
    assert!(busy.active.is_some());
    drop(busy);
    account.reap_idle();
    assert!(account.lock()?.active.is_none());
    Ok(())
}

#[test]
fn hello_is_required_exactly_once_and_old_versions_close() {
    let account = Arc::<Account<Arc<Handle>>>::default();
    let handle = Arc::default();
    for request in [
        Request::Guard {
            action: GuardAction::Release,
        },
        Request::PrepareCore(start(FIRST)),
        Request::ConfirmCore {
            start: start(FIRST),
            fallback: None,
        },
        Request::ReprepareRollback {
            start: start(FIRST),
            ticket: FIRST,
        },
        Request::StartCore(start(FIRST)),
        Request::Status {},
        Request::StopCore { instance: FIRST },
        Request::Hello {
            protocol: PROTOCOL_VERSION - 1,
        },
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
    for case in 0..7 {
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
            5 => changed.startup = crate::protocol::Startup::ControllerOnly([5; 32]),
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

fn confirm(
    client: &mut Client,
    request: &StartCore,
    fallback: Option<NonZeroU64>,
) -> Result<NonZeroU64, ErrorCode> {
    let message = Request::ConfirmCore {
        start: request.clone(),
        fallback,
    };
    match send(client, message, &Arc::default()) {
        Response::Confirmed {
            start: actual,
            ticket,
        } if actual == *request => Ok(ticket),
        Response::Error { code } => Err(code),
        Response::Hello { .. }
        | Response::Prepared(_)
        | Response::Confirmed { .. }
        | Response::Started { .. }
        | Response::Stopped { .. }
        | Response::Guard { .. }
        | Response::Status { .. } => Err(ErrorCode::Internal),
    }
}

fn stage(client: &mut Client, request: &StartCore, handle: &Arc<Handle>) {
    assert_eq!(
        send(client, Request::PrepareCore(request.clone()), handle),
        Response::Prepared(request.clone())
    );
}

fn successor() -> Result<StartCore, ErrorCode> {
    let mut standby = start(FIRST.checked_add(2).ok_or(ErrorCode::Internal)?);
    standby.kernel = KernelKind::Mihomo;
    Ok(standby)
}

#[test]
fn delayed_rollback_rechecks_the_same_pipe_and_bytes_once_before_stop() -> Result<(), ErrorCode> {
    let fallback = successor()?;
    for paired in [true, false] {
        let account = Arc::default();
        let mut backup = open(&account);
        let mut target = open(&account);
        let original = Arc::default();
        let restored = Arc::default();
        let live = Arc::default();
        stage(&mut backup, &fallback, &original);
        let ticket = confirm(&mut backup, &fallback, None)?;
        if paired {
            stage(&mut target, &start(FIRST), &live);
            confirm(&mut target, &start(FIRST), Some(ticket))?;
            assert!(matches!(
                send(&mut target, Request::StartCore(start(FIRST)), &live),
                Response::Started { .. }
            ));
        }
        let renew = |request: &StartCore, id| Request::ReprepareRollback {
            start: request.clone(),
            ticket: id,
        };
        let denied = Response::Error {
            code: ErrorCode::InvalidRequest,
        };
        assert_eq!(
            send(&mut backup, renew(&fallback, ticket), &restored),
            denied
        );
        backup.prepared.as_mut().ok_or(ErrorCode::Internal)?.created -= PREPARED_TTL;
        assert_eq!(
            confirm(&mut backup, &fallback, None),
            Err(ErrorCode::Occupied)
        );
        let mut changed = fallback.clone();
        changed.startup = crate::protocol::Startup::ControllerOnly([9; 32]);
        assert_eq!(
            send(&mut backup, renew(&changed, ticket), &restored),
            denied
        );
        changed.startup = fallback.startup;
        changed.delivery = [8; 32];
        assert_eq!(
            send(&mut backup, renew(&changed, ticket), &restored),
            denied
        );
        assert_eq!(
            send(&mut backup, renew(&fallback, SECOND), &restored),
            denied
        );
        assert_eq!(
            send(&mut open(&account), renew(&fallback, ticket), &restored),
            denied
        );
        assert_eq!(
            send(&mut backup, renew(&fallback, ticket), &restored),
            Response::Confirmed {
                start: fallback.clone(),
                ticket
            }
        );
        assert_eq!(confirm(&mut backup, &fallback, None)?, ticket);
        assert_eq!(live.running()?, paired);
        assert!(!original.running()? && !restored.running()?);
        if paired {
            drop(target);
            assert!(matches!(
                send(&mut backup, Request::StartCore(fallback.clone()), &original),
                Response::Started { .. }
            ));
            assert!(restored.running()? && !original.running()?);
        } else {
            backup.prepared.as_mut().ok_or(ErrorCode::Internal)?.created -= PREPARED_TTL;
            assert_eq!(
                send(&mut backup, renew(&fallback, ticket), &restored),
                denied
            );
            assert_eq!(
                confirm(&mut backup, &fallback, None),
                Err(ErrorCode::Occupied)
            );
        }
    }
    Ok(())
}

#[test]
fn failed_restage_keeps_target_and_cannot_cross_a_stop_or_another_start() -> Result<(), ErrorCode> {
    let fallback = successor()?;
    for reason in [ErrorCode::PolicyDenied, ErrorCode::Occupied] {
        let account = Arc::default();
        let mut backup = open(&account);
        let mut target = open(&account);
        let live = Arc::default();
        stage(&mut backup, &fallback, &Arc::default());
        let ticket = confirm(&mut backup, &fallback, None)?;
        stage(&mut target, &start(FIRST), &live);
        confirm(&mut target, &start(FIRST), Some(ticket))?;
        assert!(matches!(
            send(&mut target, Request::StartCore(start(FIRST)), &live),
            Response::Started { .. }
        ));
        backup.prepared.as_mut().ok_or(ErrorCode::Internal)?.created -=
            PREPARED_TTL - HANDOFF_BUDGET;
        let request = Request::ReprepareRollback {
            start: fallback.clone(),
            ticket,
        };
        let response = backup.handle(request.clone(), |actual| {
            assert_eq!(actual, &fallback);
            if reason == ErrorCode::PolicyDenied {
                return Err(reason);
            }
            assert!(account.stop_all()?);
            assert!(matches!(
                launch(&mut open(&account), SECOND, &Arc::default()),
                Response::Started { .. }
            ));
            Ok(|| Err(ErrorCode::Internal))
        });
        assert_eq!(response, Response::Error { code: reason });
        assert_eq!(live.running()?, reason == ErrorCode::PolicyDenied);
        assert_eq!(
            send(&mut backup, request, &live),
            Response::Error {
                code: ErrorCode::InvalidRequest
            }
        );
        assert_eq!(
            confirm(&mut backup, &fallback, None),
            Err(ErrorCode::InvalidRequest)
        );
    }
    Ok(())
}

#[test]
fn handoff_requires_time_for_both_starts_before_retiring_the_active_core() -> Result<(), ErrorCode>
{
    let account = Arc::default();
    let mut active = open(&account);
    let live = Arc::default();
    assert!(matches!(
        launch(&mut active, SECOND, &live),
        Response::Started { .. }
    ));
    let mut target = open(&account);
    let mut backup = open(&account);
    let request = start(FIRST);
    let fallback = successor()?;
    stage(&mut target, &request, &Arc::default());
    stage(&mut backup, &fallback, &Arc::default());
    let ticket = confirm(&mut backup, &fallback, None)?;
    let age = PREPARED_TTL - HANDOFF_BUDGET;
    target.prepared.as_mut().ok_or(ErrorCode::Internal)?.created -= age;
    assert_eq!(
        confirm(&mut target, &request, None),
        Err(ErrorCode::Occupied)
    );
    target.prepared.as_mut().ok_or(ErrorCode::Internal)?.created += age;
    account
        .lock()?
        .confirmed
        .get_mut(&ticket)
        .ok_or(ErrorCode::Internal)?
        .created -= age;
    assert_eq!(
        confirm(&mut target, &request, Some(ticket)),
        Err(ErrorCode::Occupied)
    );
    assert!(live.running()?);
    assert_eq!(confirm(&mut backup, &fallback, None)?, ticket);
    confirm(&mut target, &request, Some(ticket))?;
    drop(active);
    account
        .lock()?
        .confirmed
        .get_mut(&ticket)
        .ok_or(ErrorCode::Internal)?
        .created -= PREPARED_TTL - ROLLBACK_BUDGET;
    assert_eq!(
        send(&mut target, Request::StartCore(request), &live),
        Response::Error {
            code: ErrorCode::Occupied
        }
    );
    assert!(!live.running()?);
    Ok(())
}

#[test]
fn only_the_paired_pipe_survives_a_launch_attempt() -> Result<(), ErrorCode> {
    let fallback = successor()?;
    for fails in [false, true] {
        let account = Arc::default();
        let mut target = open(&account);
        let mut standby = open(&account);
        let mut other = open(&account);
        let restored = Arc::default();
        let new = Arc::default();
        stage(&mut other, &fallback, &Arc::default());
        confirm(&mut other, &fallback, None)?;
        stage(&mut standby, &fallback, &restored);
        let ticket = confirm(&mut standby, &fallback, None)?;
        if fails {
            assert_eq!(
                target.handle(Request::PrepareCore(start(FIRST)), |_| {
                    Ok(|| Err(ErrorCode::LaunchFailed))
                }),
                Response::Prepared(start(FIRST))
            );
        } else {
            stage(&mut target, &start(FIRST), &new);
        }
        confirm(&mut target, &start(FIRST), Some(ticket))?;
        let result = send(&mut target, Request::StartCore(start(FIRST)), &new);
        if fails {
            assert_eq!(
                result,
                Response::Error {
                    code: ErrorCode::LaunchFailed
                }
            );
        } else {
            assert!(matches!(result, Response::Started { .. }));
            assert_eq!(new.running(), Ok(true));
            assert_eq!(
                send(&mut target, Request::StopCore { instance: FIRST }, &new),
                Response::Stopped {
                    instance: FIRST,
                    was_running: true
                }
            );
        }
        assert_eq!(
            confirm(&mut other, &fallback, None),
            Err(ErrorCode::Occupied)
        );
        assert_eq!(confirm(&mut standby, &fallback, None)?, ticket);
        let commit = Request::StartCore(fallback.clone());
        assert_eq!(
            send(&mut other, commit.clone(), &new),
            Response::Error {
                code: ErrorCode::Occupied
            }
        );
        assert!(matches!(
            send(&mut standby, commit.clone(), &new),
            Response::Started {
                kernel: KernelKind::Mihomo,
                ..
            }
        ));
        assert_eq!(
            send(&mut standby, commit, &new),
            Response::Error {
                code: ErrorCode::InvalidRequest
            }
        );
        assert_eq!(restored.running(), Ok(true));
        assert_eq!(new.running(), Ok(false));
    }
    Ok(())
}

#[test]
fn pairing_requires_a_live_confirmed_successor_at_both_boundaries() -> Result<(), ErrorCode> {
    let account = Arc::default();
    let mut target = open(&account);
    let new = Arc::default();
    stage(&mut target, &start(FIRST), &new);
    let mut standby = open(&account);
    stage(&mut standby, &start(SECOND), &Arc::default());
    let wrong = confirm(&mut standby, &start(SECOND), None)?;
    assert_eq!(
        confirm(&mut target, &start(FIRST), Some(wrong)),
        Err(ErrorCode::Occupied)
    );
    let fallback = successor()?;
    let mut backup = open(&account);
    stage(&mut backup, &fallback, &Arc::default());
    let ticket = confirm(&mut backup, &fallback, None)?;
    account
        .lock()?
        .confirmed
        .get_mut(&ticket)
        .ok_or(ErrorCode::Internal)?
        .created -= PREPARED_TTL;
    assert_eq!(
        confirm(&mut target, &start(FIRST), Some(ticket)),
        Err(ErrorCode::Occupied)
    );
    let mut live = open(&account);
    stage(&mut live, &fallback, &Arc::default());
    let paired = confirm(&mut live, &fallback, None)?;
    confirm(&mut target, &start(FIRST), Some(paired))?;
    drop(live);
    assert_eq!(
        confirm(&mut target, &start(FIRST), Some(paired)),
        Err(ErrorCode::Occupied)
    );
    assert_eq!(
        send(&mut target, Request::StartCore(start(FIRST)), &new),
        Response::Error {
            code: ErrorCode::Occupied
        }
    );
    assert_eq!(new.running(), Ok(false));
    Ok(())
}

#[test]
fn installer_stop_or_another_launch_revokes_the_paired_rollback() -> Result<(), ErrorCode> {
    let fallback = successor()?;
    for installer in [true, false] {
        let account = Arc::default();
        let mut standby = open(&account);
        let mut target = open(&account);
        let handle = Arc::default();
        stage(&mut standby, &fallback, &handle);
        stage(&mut target, &start(FIRST), &handle);
        let ticket = confirm(&mut standby, &fallback, None)?;
        confirm(&mut target, &start(FIRST), Some(ticket))?;
        assert!(matches!(
            send(&mut target, Request::StartCore(start(FIRST)), &handle),
            Response::Started { .. }
        ));
        if installer {
            assert_eq!(account.stop_all(), Ok(true));
        } else {
            drop(target);
            assert!(matches!(
                launch(&mut open(&account), FIRST, &handle),
                Response::Started { .. }
            ));
        }
        assert_eq!(
            send(&mut standby, Request::StartCore(fallback.clone()), &handle),
            Response::Error {
                code: ErrorCode::Occupied
            }
        );
        assert_eq!(handle.running(), Ok(false));
    }
    Ok(())
}
