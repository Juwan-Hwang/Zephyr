//! The only selectors exposed to IPC are indices in the published source
//! generation. The backend owns all service names, tags, paths and deadlines.
use super::{main_document, CoreState, ExpectedRun};
use serde::Deserialize;

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Request {
    Read { group: usize },
    Pin { group: usize, member: usize },
    Automatic { group: usize },
}

#[tauri::command]
#[cfg_attr(
    not(any(target_os = "linux", target_os = "macos")),
    expect(clippy::unused_async, reason = "the host has no isolated transport")
)]
pub(crate) async fn kernel_balancer(
    window: tauri::WebviewWindow,
    state: tauri::State<'_, CoreState>,
    run: ExpectedRun,
    request: Request,
) -> Result<Option<usize>, &'static str> {
    let url = window.url().map_err(|_error| "unavailable")?;
    if !main_document(window.label(), &url) {
        return Err("denied");
    }
    let (group, member) = match request {
        Request::Read { group } => (group, None),
        Request::Pin { group, member } => (group, Some(Some(member))),
        Request::Automatic { group } => (group, Some(None)),
    };
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = (state, run, group, member);
        Err("no_private_transport")
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        use crate::core_manager::core::{
            core_process::{user_stop_count, user_stopped_since},
            CORE_START_LOCK,
        };
        use crate::kernel::{control::ready::DispatchError, supervisor::routed::Action};
        use tokio::time::{Duration, Instant};
        let epoch = user_stop_count();
        let _start = CORE_START_LOCK.try_lock().map_err(|_busy| "busy")?;
        let peer = {
            let core = state.0.lock().map_err(|_lock| "unavailable")?;
            let owner = current(&core, &run).ok_or("stale")?;
            core.process()
                .and_then(|child| child.balancer_peer(owner))
                .ok_or("unavailable")?
        };
        let active = || {
            !user_stopped_since(epoch)
                && state
                    .0
                    .lock()
                    .is_ok_and(|core| current(&core, &run) == Some(peer.owner()))
        };
        let action = member.map_or(Action::Read, Action::Set);
        let result = peer
            .dispatch(
                group,
                action,
                Instant::now() + Duration::from_secs(3),
                &active,
            )
            .await
            .map_err(|error| match error {
                DispatchError::Unsent => "unavailable",
                DispatchError::Unconfirmed => "unconfirmed",
            })?;
        active().then_some(result).ok_or("stale")
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn current(
    core: &super::CoreData,
    run: &ExpectedRun,
) -> Option<crate::kernel::supervisor::ProcessOwner> {
    let owner = core.extension_session()?.owner;
    (core.kernel() == zephyr_kernel::KernelKind::Xray
        && run.matches(owner.run)
        && core.instance_revision() == owner.run.instance
        && core.started_at().is_some()
        && !core.runtime_reload_unconfirmed())
    .then_some(owner)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_scoped_actions_and_explicit_reset_are_accepted() {
        for text in [
            r#"{"action":"pin","group":0}"#,
            r#"{"action":"pin","group":0,"member":null}"#,
            r#"{"action":"automatic","group":0,"member":0}"#,
            r#"{"action":"read","group":0,"path":"local"}"#,
            r#"{"action":"read","group":"tag"}"#,
        ] {
            assert!(serde_json::from_str::<Request>(text).is_err());
        }
        assert!(matches!(
            serde_json::from_str::<Request>(r#"{"action":"automatic","group":2}"#),
            Ok(Request::Automatic { group: 2 })
        ));
    }
}
