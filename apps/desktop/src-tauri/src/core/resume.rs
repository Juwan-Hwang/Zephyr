//! The network clock may skip intermediate events. Each probe, including the
//! confirmation under the start lock, belongs to one published primary only.
use super::{core_process, CoreData, CoreState};
use crate::kernel::{
    control::ready::{bundled_facts, bundled_handshake, interactive, DispatchError},
    state::{AcceptedText, ProfileSource, RunRef, TunPatch},
    supervisor::{network, observe::ExtensionWake, PrimaryPeer},
};
use std::{sync::Arc, time::Duration};
use tauri::{AppHandle, Manager as _};
use tokio::time::Instant;
use zephyr_kernel::{control::ProxyEndpoint, ClashRequest, KernelKind};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Health {
    Verified,
    Stalled,
    Unknown,
}

/// Never infer a dead kernel from a foreign listener, an authentication
/// rejection or a failed ownership check. Only a request sent over a verified
/// socket can contribute to a restart decision.
fn challenge(
    result: Result<hyper::StatusCode, DispatchError>,
    expected: hyper::StatusCode,
) -> Health {
    match result {
        Ok(status) if status == expected => Health::Verified,
        Err(DispatchError::Unconfirmed) => Health::Stalled,
        Ok(_) | Err(DispatchError::Unsent) => Health::Unknown,
    }
}

/// Missing settings default to off. A failed parse or a non-boolean switch
/// must not exempt a stalled controller from route verification.
fn delivered_tun(text: &str) -> Option<bool> {
    let document = serde_yaml::from_str::<serde_yaml::Value>(text).ok()?;
    document_tun(&document)
}

fn document_tun(document: &serde_yaml::Value) -> Option<bool> {
    use zephyr_core::config::sanitizer::merged_mapping_get;
    let Some(tun) = merged_mapping_get(document.as_mapping()?, "tun", 0) else {
        return Some(false);
    };
    match merged_mapping_get(tun.as_mapping()?, "enable", 0) {
        Some(value) => value.as_bool(),
        None => Some(false),
    }
}

/// A wake may recover the current delivery, not activate a pending profile
/// update or change the listener used by the system proxy.
pub(super) struct Restart {
    source: Option<Arc<ProfileSource>>,
    proxy: Option<ProxyEndpoint>,
    tun: bool,
    patched: bool,
}

impl Restart {
    pub(super) const fn preferences(&self, prefs: &mut core_process::GlobalPreferences) {
        // A successful PATCH can outlive the webview or a failed settings save.
        if self.patched {
            prefs.tun_enabled = Some(self.tun);
        }
    }

    pub(super) fn bind(
        &self,
        source: Option<&ProfileSource>,
        delivery: &str,
        accepted: Option<&mut AcceptedText>,
    ) -> bool {
        let Some(text) = accepted else { return false };
        if !self.accepts(source, delivery) {
            return false;
        }
        text.wake_tun = self.patched.then_some(self.tun);
        true
    }

    fn accepts(&self, source: Option<&ProfileSource>, delivery: &str) -> bool {
        self.source.as_deref() == source
            && serde_yaml::from_str::<serde_yaml::Value>(delivery).is_ok_and(|document| {
                document_tun(&document) == Some(self.tun)
                    && core_process::extract_configured_proxy_endpoint_from_yaml(&document)
                        == self.proxy
            })
    }
}

pub(super) struct Wake {
    pub(super) stops: u64,
    pub(super) started: std::time::Instant,
    network: u64,
    run: RunRef,
    port: u16,
    proxy: Option<ProxyEndpoint>,
    text: Arc<AcceptedText>,
    tun_patch: Option<TunPatch>,
    delivered_tun: tokio::sync::OnceCell<Option<bool>>,
    secret: String,
    peer: PrimaryPeer,
}

impl Wake {
    fn capture(state: &CoreState, revision: u64) -> Option<Self> {
        let stops = core_process::user_stop_count();
        let core = state.0.lock().ok()?;
        let applied = core.applied()?;
        if applied
            .tun_patch
            .is_some_and(|patch| patch.enabled.is_none())
        {
            return None;
        }
        let run = applied.run;
        let peer = match core.process() {
            Some(child) => child.primary_peer(run),
            #[cfg(target_os = "macos")]
            None if super::tun_manager::is_tun_mode() => {
                PrimaryPeer::privileged(run, core.privileged_owner()?)
            }
            None => return None,
        };
        let wake = Self {
            stops,
            started: core.started_at()?,
            network: revision,
            run,
            port: core.last_port().filter(|port| *port != 0)?,
            proxy: core.last_proxy_endpoint(),
            text: Arc::clone(&applied.text),
            tun_patch: applied.tun_patch,
            delivered_tun: tokio::sync::OnceCell::new(),
            secret: core.last_secret().to_owned(),
            peer,
        };
        drop(core);
        (!wake.secret.is_empty() && wake.current(state)).then_some(wake)
    }

    pub(super) fn current(&self, state: &CoreState) -> bool {
        network::awake_at(self.network)
            && !core_process::user_stopped_since(self.stops)
            && !super::tun_manager::is_tun_toggling()
            && state.0.lock().is_ok_and(|core| {
                same_delivery(&core, self.run, self.started, self.port, &self.secret)
                    && core.last_proxy_endpoint() == self.proxy
                    && core.applied().is_some_and(|applied| {
                        Arc::ptr_eq(&self.text, &applied.text)
                            && applied.tun_patch == self.tun_patch
                    })
                    && match core.process() {
                        Some(child) => self.peer.owns_child(child),
                        #[cfg(target_os = "macos")]
                        None => {
                            super::tun_manager::is_tun_mode()
                                && self.peer.owns_root(core.privileged_owner())
                        }
                        #[cfg(not(target_os = "macos"))]
                        None => false,
                    }
            })
    }

    async fn probe(&self, state: &CoreState) -> Health {
        use hyper::StatusCode;
        let deadline = Instant::now() + Duration::from_secs(6);
        let request = ClashRequest::version();
        for (token, expected) in [
            (self.secret.as_str(), StatusCode::OK),
            ("invalid-challenge", StatusCode::UNAUTHORIZED),
        ] {
            let result = Box::pin(interactive(
                &self.peer,
                self.port,
                token,
                &request,
                4096,
                deadline,
                || self.current(state),
            ))
            .await;
            if !self.current(state) {
                return Health::Unknown;
            }
            let health = challenge(result.map(|(status, _)| status), expected);
            if health != Health::Verified {
                return health;
            }
        }
        // A missing settings reply or a stale listener is not a controller stall.
        match tokio::time::timeout_at(deadline, self.listeners(state, deadline)).await {
            Ok(Some(())) if self.current(state) => Health::Verified,
            _ => Health::Unknown,
        }
    }

    async fn listeners(&self, state: &CoreState, deadline: Instant) -> Option<()> {
        let (status, bytes) = interactive(
            &self.peer,
            self.port,
            &self.secret,
            &ClashRequest::get_configs(),
            64 * 1024,
            deadline,
            || self.current(state),
        )
        .await
        .ok()?;
        if status != hyper::StatusCode::OK {
            return None;
        }
        let (facts, authentication) = bundled_facts(&serde_json::from_slice(&bytes).ok()?);
        if facts.endpoint.confirmed()? != self.proxy {
            return None;
        }
        let tun = self.tun_enabled().await?;
        if facts.tun_enabled.confirmed()? != tun || !self.current(state) {
            return None;
        }
        if let Some(proxy) = self.proxy {
            let socket = self.peer.connect(proxy.port, deadline).await?;
            bundled_handshake(socket, proxy.scheme, authentication).await?;
        }
        Some(())
    }

    async fn tun_enabled(&self) -> Option<bool> {
        if let Some(patch) = self.tun_patch {
            return patch.enabled;
        }
        *self
            .delivered_tun
            .get_or_init(|| async {
                let text = Arc::clone(&self.text);
                tokio::task::spawn_blocking(move || delivered_tun(text.delivered()))
                    .await
                    .ok()?
            })
            .await
    }

    pub(super) async fn restart(&self) -> Option<Restart> {
        Some(Restart {
            source: self.text.profile.clone(),
            proxy: self.proxy,
            tun: self.tun_enabled().await?,
            patched: self.tun_patch.is_some() || self.text.wake_tun.is_some(),
        })
    }

    async fn routes_current(&self, state: &CoreState) -> bool {
        let deadline = Instant::now() + Duration::from_secs(4);
        let Ok(Some(enabled)) = tokio::time::timeout_at(deadline, self.tun_enabled()).await else {
            return false;
        };
        if !enabled {
            return self.current(state);
        }
        // A privileged process receipt alone cannot attest routes or DNS.
        #[cfg(not(target_os = "linux"))]
        return false;
        #[cfg(target_os = "linux")]
        {
            Self::sample_routes(state, deadline).await && self.current(state)
        }
    }

    #[cfg(target_os = "linux")]
    async fn sample_routes(state: &CoreState, deadline: Instant) -> bool {
        let owner = state
            .0
            .lock()
            .ok()
            .and_then(|core| core.process()?.identity());
        let result = tokio::time::timeout_at(
            deadline,
            tokio::task::spawn_blocking(move || {
                crate::kernel::supervisor::linux::tun::sample(owner?)
            }),
        )
        .await;
        matches!(result, Ok(Ok(Some(()))))
    }

    pub(super) async fn network_current(&self, app: &AppHandle, state: &CoreState) -> bool {
        if !self.current(state) {
            return false;
        }
        let routes = self.routes_current(state).await;
        if !self.current(state) {
            return false;
        }
        if !routes {
            crate::emit_warn!(
                System,
                SYS_RESUMED_HEALTH_CHECK,
                "TUN ownership, dual-stack routes or resolver routes unconfirmed, keeping current process"
            );
        }
        let handle = app.clone();
        let proxy = self.proxy;
        let checked = tokio::time::timeout(
            Duration::from_secs(6),
            tokio::task::spawn_blocking(move || crate::sys_proxy::wake_matches(&handle, proxy)),
        )
        .await;
        let current = self.current(state);
        if current && !matches!(checked, Ok(Ok(true))) {
            crate::emit_warn!(
                System,
                SYS_RESUMED_HEALTH_CHECK,
                "System proxy ownership unconfirmed, keeping current process and proxy settings"
            );
            return false;
        }
        current && routes
    }

    pub(super) async fn still_stalled(&self, state: &CoreState) -> bool {
        let changes = network::observe();
        if !self.current(state)
            || network::sample(&changes, self.probe(state)).await != Some(Health::Stalled)
        {
            return false;
        }
        #[cfg(target_os = "macos")]
        if !self.peer.attested().await {
            return false;
        }
        self.current(state)
    }
}

fn same_delivery(
    core: &CoreData,
    run: RunRef,
    started: std::time::Instant,
    port: u16,
    secret: &str,
) -> bool {
    core.kernel() == KernelKind::Mihomo
        && core.extension_session().is_none()
        && !core.runtime_reload_unconfirmed()
        && core.run_ref() == Some(run)
        && core.instance_revision() == run.instance
        && core.started_at() == Some(started)
        && core.last_port() == Some(port)
        && core.last_secret() == secret
}

async fn check_extension(app: &AppHandle, state: &CoreState, wake: ExtensionWake, stops: u64) {
    let current = || {
        !core_process::user_stopped_since(stops)
            && state.0.lock().is_ok_and(|core| wake.current(&core))
    };
    let authorized = || {
        let handle = app.clone();
        let access = wake.access();
        tokio::task::spawn_blocking(move || {
            crate::kernel::prepared::native::authorize_extension(&handle, &access).is_ok()
        })
    };
    let deadline = Instant::now() + Duration::from_secs(6);
    let verified = tokio::time::timeout_at(deadline, async {
        current()
            && matches!(authorized().await, Ok(true))
            && current()
            && wake.probe(deadline).await
            && current()
            && matches!(authorized().await, Ok(true))
    })
    .await;
    if current() && !matches!(verified, Ok(true)) {
        crate::emit_warn!(
            System,
            SYS_RESUMED_HEALTH_CHECK,
            "Extension authorization or local readiness unconfirmed, keeping current process"
        );
    }
}

async fn check(app: &AppHandle, state: &CoreState, revision: u64) -> Option<Wake> {
    let stops = core_process::user_stop_count();
    let extension = {
        let core = state.0.lock().ok()?;
        ExtensionWake::capture(&core, revision)
    };
    if let Some(wake) = extension {
        check_extension(app, state, wake, stops).await;
        return None;
    }
    let wake = Wake::capture(state, revision)?;
    let mut stalls = 0;
    for attempt in 0..3 {
        if attempt != 0 {
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        match wake.probe(state).await {
            Health::Verified => {
                if !wake.network_current(app, state).await {
                    return None;
                }
                crate::emit_info!(
                    System,
                    SYS_RESUMED_CORE_HEALTHY,
                    "Primary controller and local listeners verified after network change"
                );
                return None;
            }
            Health::Unknown => stalls = 0,
            Health::Stalled => stalls += 1,
        }
    }
    if !wake.current(state) {
        return None;
    }
    if stalls == 3 {
        return wake.network_current(app, state).await.then_some(wake);
    }
    crate::emit_warn!(
        System,
        SYS_RESUMED_HEALTH_CHECK,
        "Primary controller ownership or readiness unconfirmed, keeping current process"
    );
    None
}

/// A single consumer handles both resume and interface changes. Cancel only
/// read-only work. If a new event arrives during a restart, the receiver
/// retains the newest revision for another pass after publication.
pub(crate) fn install(app: &AppHandle) {
    let mut changes = network::observe();
    let mut last_wake = changes.borrow().wake;
    let handle = app.clone();
    tauri::async_runtime::spawn(async move {
        while changes.changed().await.is_ok() {
            let event = *changes.borrow_and_update();
            if event.sleeping {
                continue;
            }
            // A resolver change can coalesce with wake before this task runs.
            if event.wake != last_wake {
                last_wake = event.wake;
                crate::handle_system_resume(&handle);
            }
            let revision = event.revision;
            let state = handle.state::<CoreState>();
            let Some(Some(wake)) =
                network::sample(&changes, check(&handle, &state, revision)).await
            else {
                continue;
            };
            match Box::pin(core_process::start_core_after_pending(
                handle.clone(),
                state,
                &wake,
            ))
            .await
            {
                Ok(result) => crate::backend_event::emit_to_main(
                    &handle,
                    "core-restarted-after-resume",
                    serde_json::json!({"run": result.run}),
                ),
                Err(error)
                    if matches!(
                        error.as_str(),
                        core_process::CORE_START_SUPERSEDED
                            | core_process::CORE_STOPPED_MEANWHILE
                            | core_process::CORE_STOPPED_BEFORE_START
                            | core_process::CORE_STILL_STOPPING
                    ) => {}
                Err(_) => crate::emit_error!(
                    System,
                    SYS_RESUMED_CORE_RESTART,
                    "Could not restart the unresponsive primary"
                ),
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use hyper::StatusCode;

    #[test]
    fn only_a_known_tun_off_delivery_can_skip_route_checks() {
        for off in ["rules: []", "tun: {}", "tun: {enable: false}"] {
            assert_eq!(delivered_tun(off), Some(false));
        }
        for on in [
            "<<: {tun: {enable: true}}",
            "tun: {<<: {enable: true}}",
            "!custom tun: { !custom enable: true }",
            "tun: {<<: {enable: false}, enable: true}",
        ] {
            assert_eq!(delivered_tun(on), Some(true));
        }
        for unknown in ["tun: [", "[]", "tun: true", "tun: {enable: 'yes'}"] {
            assert_eq!(delivered_tun(unknown), None);
        }
    }

    #[test]
    fn wake_restart_keeps_the_live_patch_without_changing_saved_preferences() {
        for tun in [true, false] {
            let source = ProfileSource {
                name: "live.yaml".into(),
                original: format!("mixed-port: 7890\ntun: {{enable: {}}}", !tun),
            };
            let restart = Restart {
                source: Some(Arc::new(source)),
                tun,
                patched: true,
                proxy: Some(ProxyEndpoint::http(7890)),
            };
            let profile = restart.source.as_deref().unwrap();
            let saved = core_process::GlobalPreferences {
                tun_enabled: Some(!tun),
                ..Default::default()
            };
            let mut prefs = saved.clone();
            restart.preferences(&mut prefs);
            let (candidate, _, _) =
                core_process::prepare_runtime_config(&profile.original, "test", Some(&prefs))
                    .unwrap();
            assert_eq!(saved.tun_enabled, Some(!tun));
            assert!(restart.accepts(Some(profile), &candidate));
            assert!(!restart.accepts(Some(profile), &profile.original));
            assert!(!restart.accepts(None, &candidate));
            let updated = ProfileSource {
                name: profile.name.clone(),
                original: "mixed-port: 7890".into(),
            };
            assert!(!restart.accepts(Some(&updated), &candidate));

            let mut route = crate::speed_test::route_from_config(&candidate);
            assert!(restart.bind(Some(profile), &candidate, route.confirmed_config.as_mut()));
            let mut core = CoreData::new();
            core.set_confirmed_runtime_config(Some(profile.original.clone()));
            core.applied.as_mut().unwrap().record_tun_patch(Some(tun));
            let previous = core.run_ref();
            core.record_applied(
                route.confirmed_config,
                route.revision,
                route.report,
                route.dns,
            );
            assert_ne!(core.run_ref(), previous);
            assert_eq!(core.applied().unwrap().tun_patch, None);
            let shown = |core: &CoreData, running| {
                crate::tray::TrayTun::snapshot(core, running)
                    .resolve(|| None, || saved.tun_enabled.unwrap())
            };
            assert_eq!(shown(&core, true), Some(tun));
            assert_eq!(
                shown(&core, true).map(|enabled| !enabled),
                saved.tun_enabled
            );
            assert_eq!(shown(&core, false), saved.tun_enabled);
            core.applied.as_mut().unwrap().record_tun_patch(None);
            assert_eq!(shown(&core, true), None);
            core.set_confirmed_runtime_config(Some(profile.original.clone()));
            assert_eq!(shown(&core, true), saved.tun_enabled);
        }
    }

    #[test]
    fn wake_restart_rejects_changed_or_unreadable_delivery() {
        let restart = Restart {
            source: None,
            tun: false,
            patched: false,
            proxy: Some(ProxyEndpoint::http(7890)),
        };
        assert!(restart.accepts(None, "<<: {mixed-port: 7890}"));
        let mut text = AcceptedText::new("mixed-port: 7890");
        assert!(restart.bind(None, "mixed-port: 7890", Some(&mut text)));
        assert_eq!(text.wake_tun, None);
        for candidate in [
            "socks-port: 7890",
            "mixed-port: 7891",
            "mixed-port: 7890\ntun: {enable: 'no'}",
            "mixed-port: 7890\ntun: {enable: true}",
            "mixed-port: 7890\ntun: [",
        ] {
            assert!(!restart.accepts(None, candidate));
        }
    }

    #[test]
    fn a_replaced_controller_or_failed_challenge_never_counts_as_a_stall() {
        assert_eq!(
            challenge(Err(DispatchError::Unsent), StatusCode::OK),
            Health::Unknown
        );
        assert_eq!(
            challenge(Ok(StatusCode::OK), StatusCode::UNAUTHORIZED),
            Health::Unknown
        );
        assert_eq!(
            challenge(Ok(StatusCode::UNAUTHORIZED), StatusCode::OK),
            Health::Unknown
        );
        assert_eq!(
            challenge(Err(DispatchError::Unconfirmed), StatusCode::OK),
            Health::Stalled
        );
        assert_eq!(
            challenge(Ok(StatusCode::OK), StatusCode::OK),
            Health::Verified
        );
    }

    #[test]
    fn confirmed_tun_patch_tracks_only_the_current_delivery() {
        let mut core = CoreData::new();
        let source = "tun: {enable: false}";
        core.set_confirmed_runtime_config(Some(source.to_owned()));
        let run = core.run_ref().unwrap();
        core.applied.as_mut().unwrap().record_tun_patch(Some(true));
        let first = core.applied().unwrap().tun_patch;
        assert_eq!(core.runtime_facts().tun_enabled.confirmed(), Some(true));
        core.applied.as_mut().unwrap().record_tun_patch(Some(false));
        assert_eq!(core.runtime_facts().tun_enabled.confirmed(), Some(false));
        core.applied.as_mut().unwrap().record_tun_patch(Some(true));
        assert_ne!(core.applied().unwrap().tun_patch, first);
        assert_eq!(core.run_ref(), Some(run));
        assert_eq!(core.confirmed_runtime_config(), Some(source));
        core.set_confirmed_runtime_config(Some(source.to_owned()));
        assert_eq!(core.applied().unwrap().tun_patch, None);
        assert_eq!(core.runtime_facts().tun_enabled.confirmed(), None);
    }

    #[test]
    fn wake_authority_expires_on_reload_even_with_the_same_start_time_and_port() {
        let mut core = CoreData::new();
        let started = std::time::Instant::now();
        core.set_started_at(Some(started));
        core.set_last_port(Some(1234));
        core.set_last_secret("test".to_owned());
        core.set_confirmed_runtime_config(Some("rules: []".to_owned()));
        let original = core.run_ref().unwrap();
        let matches = |core: &CoreData| same_delivery(core, original, started, 1234, "test");
        assert!(matches(&core));
        core.set_last_secret("changed".to_owned());
        assert!(!matches(&core));
        core.set_last_secret("test".to_owned());
        core.set_confirmed_runtime_config(Some("rules: []".to_owned()));
        assert!(!matches(&core));
        let current = core.run_ref().unwrap();
        core.mark_runtime_reload_unconfirmed();
        assert!(!same_delivery(&core, current, started, 1234, "test"));
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    #[ignore = "requires ZEPHYR_RELEASE_DIR with the official unpacked baseline"]
    async fn official_wake_requires_a_current_owned_controller() -> std::io::Result<()> {
        use crate::kernel::supervisor::bundled::{tests::switch_fixture, Capture};
        use tokio::io::AsyncReadExt as _;
        let home = tempfile::tempdir()?;
        let core = switch_fixture(home.path(), 1, false, 1).await?;
        let state = CoreState(std::sync::Mutex::new(core));
        let before = Wake::capture(&state, network::revision()).unwrap();
        assert_eq!(before.probe(&state).await, Health::Verified);
        assert!(Capture::read(&state.0.lock().unwrap()).is_some());
        network::power(true);
        network::invalidate();
        let suspended = Wake::capture(&state, network::revision());
        let bundled = Capture::read(&state.0.lock().unwrap());
        network::power(false);
        assert!(suspended.is_none());
        assert!(bundled.is_none());
        assert!(!before.current(&state));
        assert!(Capture::read(&state.0.lock().unwrap()).is_some());
        let revision = network::revision();
        let wake = Wake::capture(&state, revision).unwrap();
        assert_eq!(wake.run, before.run);
        assert_eq!(wake.probe(&state).await, Health::Verified);
        assert!(!wake.still_stalled(&state).await);
        assert!(Wake::capture(&state, revision.wrapping_sub(1)).is_none());

        // Inject a contrary receipt: the real controller remains TUN-off.
        let patch = |enabled| {
            state
                .0
                .lock()
                .unwrap()
                .applied
                .as_mut()
                .unwrap()
                .record_tun_patch(enabled);
        };
        patch(None);
        assert!(!wake.current(&state));
        assert!(Wake::capture(&state, revision).is_none());
        assert!(Capture::read(&state.0.lock().unwrap()).is_none());
        patch(Some(true));
        assert!(Capture::read(&state.0.lock().unwrap()).is_none());
        let patched = Wake::capture(&state, revision).unwrap();
        let restart = patched.restart().await.unwrap();
        assert!(restart.tun && restart.patched);
        assert!(!restart.accepts(patched.text.profile.as_deref(), patched.text.delivered()));
        assert_eq!(patched.probe(&state).await, Health::Unknown);
        assert!(!patched.routes_current(&state).await);
        patch(Some(false));
        assert!(Capture::read(&state.0.lock().unwrap()).is_some());
        assert!(!patched.current(&state));
        assert!(!wake.current(&state));
        let wake = Wake::capture(&state, revision).unwrap();
        assert_eq!(wake.probe(&state).await, Health::Verified);
        assert!(wake.routes_current(&state).await);

        // A valid controller cannot confirm a different protocol on the same port.
        let proxy = wake.proxy.unwrap();
        assert!(proxy.scheme.serves_http());
        state
            .0
            .lock()
            .unwrap()
            .set_last_proxy_endpoint(Some(ProxyEndpoint::socks5h(proxy.port)));
        assert!(!wake.current(&state));
        let mismatch = Wake::capture(&state, revision).unwrap();
        assert_eq!(mismatch.probe(&state).await, Health::Unknown);
        assert!(!mismatch.still_stalled(&state).await);
        state.0.lock().unwrap().set_last_proxy_endpoint(Some(proxy));
        assert!(!mismatch.current(&state));
        assert_eq!(wake.probe(&state).await, Health::Verified);

        // The process is still alive, but this socket belongs to the test.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let publish = |port| {
            let mut core = state.0.lock().unwrap();
            let delivery = core.applied().unwrap().text.as_ref().clone();
            core.set_last_port(Some(port));
            assert!(core.run_ref().is_none());
            core.record_applied(
                Some(delivery),
                None,
                zephyr_kernel::RenderReport::default(),
                crate::kernel::state::EffectiveDns::default(),
            );
        };
        publish(port);
        let foreign = Wake::capture(&state, revision).unwrap();
        let receiver = async {
            let (mut socket, _) = listener.accept().await?;
            socket.read_to_end(&mut Vec::new()).await
        };
        let (result, bytes) = tokio::join!(
            foreign.probe(&state),
            tokio::time::timeout(Duration::from_secs(7), receiver),
        );
        assert_eq!(result, Health::Unknown);
        assert_eq!(bytes??, 0);
        assert!(!wake.current(&state));
        publish(wake.port);
        assert!(!foreign.current(&state));
        assert!(!wake.still_stalled(&state).await);
        assert_eq!(wake.probe(&state).await, Health::Unknown);
        let next = Wake::capture(&state, revision).unwrap();
        assert_eq!(next.probe(&state).await, Health::Verified);
        Ok(())
    }
}
