//! Capture and prepare outside the lifecycle locks. The ordinary selection
//! command checks the same generation and repeats the decision at dispatch.
use super::{HelperPermit, HelperQueue};
use crate::kernel::{
    commands::{main_document, ExpectedRun, STALE_WRITE},
    control::{ready, Writer},
};
use std::{sync::Arc, time::Duration};
use tauri::Manager as _;
use tokio::time::Instant;
use zephyr_kernel::{
    bridge::{BridgePlan, SourceId},
    ClashRequest,
};

#[derive(Clone)]
pub(super) struct Access {
    pub plan: Arc<BridgePlan>,
    pub queue: Arc<HelperQueue>,
}

pub(crate) struct Selection {
    access: Access,
    source: Option<SourceId>,
    permit: Option<HelperPermit>,
}

impl Selection {
    pub(crate) async fn prepare(
        app: &tauri::AppHandle,
        window: &tauri::WebviewWindow,
        expected: &ExpectedRun,
        group: &str,
        member: &str,
    ) -> Result<Option<Self>, String> {
        let state = app.state::<crate::core_manager::CoreState>();
        let (access, peer, port, secret) = {
            let core = state.0.lock().map_err(|_lock| STALE_WRITE)?;
            let run = expected.bundled(&core).ok_or(STALE_WRITE)?;
            let primary = core.process().ok_or(STALE_WRITE)?;
            let access = {
                let process = primary.0.lock().map_err(|_lock| STALE_WRITE)?;
                let Some(bridge) = process.bridge.as_ref() else {
                    return Ok(None);
                };
                let bound = bridge.access.clone();
                drop(process);
                bound
            };
            (
                access,
                primary.primary_peer(run),
                core.last_port().ok_or(STALE_WRITE)?,
                core.last_secret().to_owned(),
            )
        };
        if !main_document(window.label(), &window.url().map_err(|_error| STALE_WRITE)?) {
            return Err(STALE_WRITE.to_owned());
        }
        crate::speed_test::check_user_selection(app, group, member)?;
        Self::resolve(access, &peer, port, &secret, group, member)
            .await
            .map(Some)
    }

    pub(super) async fn resolve(
        access: Access,
        peer: &super::super::PrimaryPeer,
        port: u16,
        secret: &str,
        group: &str,
        member: &str,
    ) -> Result<Self, String> {
        let proxies = ready::selectors(peer, port, secret, || peer.current())
            .await
            .ok_or(STALE_WRITE)?;
        let providers = ready::read_primary(
            peer,
            port,
            secret,
            &ClashRequest::proxy_providers(),
            crate::core_manager::core::MAX_RESPONSE_SIZE,
            Instant::now() + Duration::from_secs(2),
            || peer.current(),
        )
        .await
        .ok_or(STALE_WRITE)?;
        let plan = Arc::clone(&access.plan);
        let selector = group.to_owned();
        let choice = member.to_owned();
        let source = tokio::task::spawn_blocking(move || {
            plan.selection_source(&selector, &choice, &proxies, &providers)
        })
        .await
        .map_err(|_join| STALE_WRITE)?
        .map_err(|_issue| STALE_WRITE)?;
        let permit = match source.as_ref() {
            Some(id) => Some(
                access
                    .queue
                    .acquire(id.clone(), Instant::now() + Duration::from_secs(15))
                    .await
                    .ok_or("The selected node's helper is unavailable")?,
            ),
            None => None,
        };
        Ok(Self {
            access,
            source,
            permit,
        })
    }

    pub(crate) fn confirm(
        &self,
        controller: &Writer<'_>,
        group: &str,
        member: &str,
    ) -> Result<(), String> {
        let read = |request| {
            controller
                .send(&request, Duration::from_secs(2))
                .ok()
                .filter(|(status, _)| status.is_success())
                .map(|(_, bytes)| bytes)
                .ok_or(STALE_WRITE)
        };
        let proxies = read(ClashRequest::proxies())?;
        let providers = read(ClashRequest::proxy_providers())?;
        let confirmed = self
            .access
            .plan
            .selection_source(group, member, &proxies, &providers)
            .map_err(|_issue| STALE_WRITE)?;
        if self.source != confirmed
            || self.permit.as_ref().is_some_and(|permit| !permit.current())
            || !controller.current()
        {
            return Err(STALE_WRITE.to_owned());
        }
        Ok(())
    }
}
