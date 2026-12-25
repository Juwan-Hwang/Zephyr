//! Reconcile the previous session before admitting ordinary startup work.
//! The GUI thread never waits for a process, self-check or retry deadline.
use super::{
    authorize, crypto, eligible, install, user_stopped_since, AppHandle, CoreState, Failure,
    Journal, Lifecycle, NativeBinding, NativeOwner, ProcessOwner, Resume, Rollback, Store,
    Supervisor,
};
use crate::{
    core_manager::core::core_process::user_stop_count,
    kernel::supervisor::retry::{PreparedRetry, RetryRequest},
};
use std::{path::Path, time::Duration};
use tauri::Manager as _;
use tokio::sync::watch;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Status {
    Checking,
    Ordinary,
    Extension,
    Stopped,
    Repair,
}

pub(crate) struct Startup(watch::Sender<Status>);

impl Default for Startup {
    fn default() -> Self {
        Self(watch::channel(Status::Checking).0)
    }
}

pub(crate) fn begin(app: &AppHandle, settings_authoritative: bool) {
    let handle = app.clone();
    let worker = app.clone();
    let stop_epoch = user_stop_count();
    tauri::async_runtime::spawn(async move {
        let task = tokio::task::spawn_blocking(move || {
            reconcile(&worker, stop_epoch, settings_authoritative)
        });
        let status = match task.await {
            Ok(Ok(status)) => status,
            Ok(Err(Failure::Stopped)) => Status::Stopped,
            Ok(Err(_)) | Err(_) => Status::Repair,
        };
        handle.state::<Startup>().0.send_replace(status);
        if status == Status::Repair {
            crate::backend_event::emit_to_main(
                &handle,
                "kernel-transition",
                serde_json::json!({"status": "recovery_failed"}),
            );
        }
    });
}

/// Only wait outside lifecycle ownership. A failed worker must not authorize
/// ordinary startup by merely dropping the sender.
pub(crate) async fn wait_for_scheduler(app: &AppHandle) -> bool {
    settled(app.state::<Startup>().0.subscribe(), true).await
}

async fn settled(mut rx: watch::Receiver<Status>, scheduler: bool) -> bool {
    let result = rx
        .wait_for(|state| *state != Status::Checking && (!scheduler || *state != Status::Repair))
        .await;
    matches!(result, Ok(status) if scheduler || *status == Status::Ordinary)
}

const BLOCKED: &str = "Kernel requires a prepared handoff or recovery";

pub(crate) async fn wait_for_ordinary(app: &AppHandle) -> Result<(), String> {
    settled(app.state::<Startup>().0.subscribe(), false)
        .await
        .then_some(())
        .ok_or_else(|| BLOCKED.to_owned())
}

pub(crate) fn require_ordinary(app: &AppHandle) -> Result<(), String> {
    (*app.state::<Startup>().0.borrow() == Status::Ordinary)
        .then_some(())
        .ok_or_else(|| BLOCKED.to_owned())
}

pub(in crate::kernel::prepared) fn can_enter(app: &AppHandle) -> bool {
    !matches!(
        *app.state::<Startup>().0.borrow(),
        Status::Checking | Status::Repair
    )
}

pub(in crate::kernel::prepared) fn handoff(app: &AppHandle) {
    app.state::<Startup>().0.send_replace(Status::Extension);
}

fn open(home: &Path) -> Result<Option<(Store, Journal)>, Failure> {
    for _ in 0..60 {
        match Store::startup(home) {
            Ok(value) => return Ok(value),
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(_) => break,
        }
    }
    Err(Failure::Frozen)
}

enum Plan {
    Restart(Box<PreparedRetry>),
    Restore(Box<Journal>, ProcessOwner),
}

fn reconcile(
    app: &AppHandle,
    stop_epoch: u64,
    settings_authoritative: bool,
) -> Result<Status, Failure> {
    let home = install::root(app).map_err(|_paths| Failure::Frozen)?;
    let Some((store, journal)) = open(&home)? else {
        return Ok(Status::Ordinary);
    };
    match journal.resume() {
        Resume::Normal if journal.active().is_none() => return Ok(Status::Ordinary),
        Resume::Stopped => return Ok(Status::Stopped),
        Resume::Repair | Resume::Discard(_) => return Err(Failure::Frozen),
        Resume::Normal | Resume::RollBack | Resume::VerifyTarget | Resume::VerifyRestore(_) => {}
    }
    if !settings_authoritative {
        return Err(Failure::Frozen);
    }
    let stopping = || user_stopped_since(stop_epoch);
    if stopping() {
        return Err(Failure::Stopped);
    }
    install::developer_access().map_err(|_disabled| Failure::Frozen)?;
    eligible(app).map_err(|_permission| Failure::Frozen)?;
    let key = crypto::kernel_snapshot_key().ok_or(Failure::Frozen)?;
    let plan = if journal.resume() == Resume::Normal {
        let retry = RetryRequest::startup(&store, journal)?;
        drop(store);
        if let Some(due) = retry.due() {
            std::thread::sleep(due.saturating_duration_since(std::time::Instant::now()));
        }
        let lease = Store::existing(&home)
            .map_err(|_io| Failure::Frozen)?
            .ok_or(Failure::Stale)?;
        Plan::Restart(Box::new(
            retry.prepare(lease, &home, &key, &|| !stopping())?,
        ))
    } else {
        // The old process lease is free, so no observation can be continued.
        // Never promote the failed target based on its persisted stage alone.
        let change = journal.active().ok_or(Failure::Frozen)?.change;
        let owner = ProcessOwner {
            operation: change.operation,
            ..ProcessOwner::primary(1)
        };
        if owner.run.durable().map_err(|_id| Failure::Frozen)?.session == change.target.run.session
        {
            return Err(Failure::Stale);
        }
        drop(store);
        Plan::Restore(Box::new(journal), owner)
    };
    let lifecycle = tokio::runtime::Handle::current()
        .block_on(Lifecycle::acquire(app))
        .map_err(|_lock| Failure::Frozen)?;
    let mut writer = Store::existing(&home)
        .map_err(|_io| Failure::Frozen)?
        .ok_or(Failure::Stale)?;
    writer.require_retired().map_err(|_io| Failure::Frozen)?;
    eligible(app).map_err(|_permission| Failure::Frozen)?;
    let slot = app.state::<CoreState>();
    let allowed = |binding: &NativeBinding| authorize(app, binding);
    let mut host =
        NativeOwner::capture(&slot.0, 0, &stopping, &allowed).map_err(|_owner| Failure::Stale)?;
    let supervisor = Supervisor::installed().map_err(|_missing| Failure::Frozen)?;
    let live = match plan {
        Plan::Restart(prepared) => {
            let admitted = lifecycle
                .with_config(|| Ok(prepared.admit(&mut writer, supervisor, &mut host)))
                .map_err(|_lock| Failure::Frozen)??;
            admitted.launch(&home, &key, &mut host)?
        }
        Plan::Restore(expected, owner) => {
            let rollback = Rollback {
                store: &mut writer,
                expected: &expected,
                owner,
                supervisor,
            };
            let claimed = lifecycle
                .with_config(|| Ok(rollback.claim(&mut host, false)))
                .map_err(|_lock| Failure::Frozen)??;
            claimed.execute(&home, &key, &mut host)?
        }
    };
    if writer.stop_requested().map_err(|_io| Failure::Frozen)? || stopping() {
        return Err(Failure::Stopped);
    }
    host.publish(live).map_err(|_evidence| Failure::Frozen)?;
    // Admission owns the lifecycle through publication, including the
    // blocking readiness proof. Release the writer before the start guard.
    drop(writer);
    drop(lifecycle);
    Ok(Status::Extension)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn pending_and_repair_cannot_release_an_ordinary_start() {
        let gate = Startup::default();
        let task = settled(gate.0.subscribe(), true);
        tokio::pin!(task);
        for state in [Status::Checking, Status::Repair] {
            gate.0.send_replace(state);
            tokio::select! {
                biased;
                _ = &mut task => panic!("scheduler released without reconciliation"),
                () = std::future::ready(()) => (),
            }
        }
        assert!(!settled(gate.0.subscribe(), false).await);
        gate.0.send_replace(Status::Stopped);
        assert!(task.await);
        for state in [Status::Stopped, Status::Extension, Status::Ordinary] {
            gate.0.send_replace(state);
            assert_eq!(
                settled(gate.0.subscribe(), false).await,
                state == Status::Ordinary
            );
        }
        let (tx, rx) = watch::channel(Status::Checking);
        drop(tx);
        assert!(!settled(rx, false).await);
    }
}
