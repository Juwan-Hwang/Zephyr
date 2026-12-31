//! Bind preparation traffic to a confirmed generation. Native sessions
//! cannot authorize network access. Managed sessions require peer verification.
use super::{fetch_dependency, DependencyError, DependencyRoute, Failure, FakeIpRanges, Policy};
use crate::{
    core_manager::{
        core::subscription::{global_mode_restore_path, with_normal_download},
        CoreData, CoreState,
    },
    kernel::state::RunRef,
};

use std::{collections::BTreeSet, path::PathBuf};
use tauri::{AppHandle, Manager as _};
use tokio::time::Instant;

use super::session::{Route, Source};

pub(super) struct Runtime {
    pub(super) app: AppHandle,
    route: Route,
}

impl Runtime {
    pub(super) const fn running(&self) -> bool {
        !matches!(self.route.source, Source::Native)
            && self.route.run.is_some()
            && self.route.endpoint.is_some()
    }

    fn inspect<T>(&self, read: impl FnOnce(&CoreData) -> T) -> Result<T, Failure> {
        let state = self.app.state::<CoreState>();
        let core = state.0.lock().map_err(|_e| Failure::Busy)?;
        if Route::read(&core)? != self.route {
            return Err(Failure::StaleRun);
        }
        let value = read(&core);
        drop(core);
        Ok(value)
    }

    pub(super) async fn retry(
        &self,
        url: &str,
        ranges: &FakeIpRanges,
        deadline: Instant,
        max_bytes: u64,
    ) -> Result<Result<Vec<u8>, DependencyError>, Failure> {
        with_normal_download(global_mode_restore_path(&self.app), async {
            if !self.running() {
                return Err(Failure::StaleRun);
            }
            #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
            if matches!(self.route.source, Source::Managed(_)) {
                let proxy = self
                    .inspect(super::ManagedProxy::capture)?
                    .ok_or(Failure::StaleRun)?;
                let result = crate::core_manager::core::fetch_util::managed::download(
                    url,
                    ranges,
                    deadline,
                    max_bytes,
                    || proxy.connect(deadline),
                    || self.inspect(|_| ()).is_ok(),
                )
                .await;
                self.inspect(|_| ())?;
                return Ok(result);
            }
            let (observed_port, secret) =
                self.inspect(|core| (core.last_port(), core.last_secret().to_owned()))?;
            let port = observed_port
                .filter(|p| *p != 0 && !secret.is_empty())
                .ok_or(Failure::StaleRun)?;
            let endpoint = crate::config_manager::core_reported_endpoint(port, &secret)
                .await
                .flatten()
                .filter(|endpoint| Some(*endpoint) == self.route.endpoint && endpoint.port != 0)
                .ok_or(Failure::StaleRun)?;
            self.inspect(|_| ())?;
            Ok(fetch_dependency(
                Some(&self.app),
                url,
                DependencyRoute::Proxy(endpoint),
                deadline,
                ranges,
                max_bytes,
            )
            .await)
        })
        .await
        .map_err(|_e| Failure::Busy)?
    }
}

impl Policy {
    /// Capture fake-IP ranges and the proxy route from the same applied
    /// snapshot. A half-started or unknown instance grants no access.
    pub fn capture(
        app: &AppHandle,
        profile: String,
        home: PathBuf,
        files: BTreeSet<String>,
        private: BTreeSet<String>,
    ) -> Result<Self, Failure> {
        let state = app.state::<CoreState>();
        let core = state.0.lock().map_err(|_e| Failure::Busy)?;
        let route = Route::read(&core)?;
        let ranges = route.ranges(&core)?;
        drop(core);
        let mut policy = route.policy(profile, home, files, private, ranges);
        policy.runtime = Some(Runtime {
            app: app.clone(),
            route,
        });
        Ok(policy)
    }

    pub(super) fn run(&self) -> Option<RunRef> {
        self.runtime.as_ref()?.route.run
    }

    pub(super) fn flight(&self) -> super::pool::Flight {
        self.runtime.as_ref().map_or((0, None), |runtime| {
            (
                runtime.route.instance,
                runtime.route.run.map(|run| run.apply),
            )
        })
    }

    pub(super) fn current(&self) -> Result<(), Failure> {
        self.runtime
            .as_ref()
            .map_or(Ok(()), |runtime| runtime.inspect(|_| ()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zephyr_kernel::control::ProxyEndpoint;

    #[test]
    fn capture_uses_applied_ranges_across_overlays_with_a_constant_base() -> Result<(), Failure> {
        let mut core = CoreData::new();
        core.set_started_at(Some(std::time::Instant::now()));
        assert_eq!(
            Route::read(&core).and_then(|r| r.ranges(&core)),
            Err(Failure::StaleRun)
        );
        let base = "dns: {<<: {fake-ip-range: 192.0.2.4/24}}";
        let mut apply = |yaml: &str, overlay: bool, address: &str| -> Result<_, Failure> {
            let mut route = crate::speed_test::route_from_config(yaml);
            route.dns.overlay = overlay;
            let previous = core.run_ref();
            core.record_applied(
                Some(crate::kernel::state::AcceptedText::new(base)),
                None,
                route.report,
                route.dns,
            );
            assert_ne!(previous, core.run_ref());
            assert_eq!(core.confirmed_runtime_config(), Some(base));
            assert_eq!(core.dns_overlay_applied(), overlay);
            let ranges = Route::read(&core).and_then(|r| r.ranges(&core))?;
            assert!(ranges.contains_host_literal(address));
            Ok(Policy::new(
                "profile".to_owned(),
                PathBuf::from("home"),
                BTreeSet::new(),
                BTreeSet::new(),
                ranges,
            )
            .scope)
        };
        let initial = apply(base, false, "192.0.2.1")?;
        let first = apply("dns: {fake-ip-range: 192.0.3.22/24}", true, "192.0.3.1")?;
        let second = apply("dns: {fake-ip-range: 192.0.4.22/24}", true, "192.0.4.1")?;
        assert_ne!(initial, first);
        assert_ne!(first, second);
        assert_eq!(
            initial,
            apply("dns: {fake-ip-range: 192.0.2.0/24}", false, "192.0.2.1")?
        );
        assert_eq!(
            apply("dns: {fake-ip-range: bad}", true, "192.0.2.1"),
            Err(Failure::StaleRun)
        );
        Ok(())
    }

    #[test]
    fn route_rejects_unconfirmed_reloads_and_late_endpoint_changes() -> Result<(), Failure> {
        let mut core = CoreData::new();
        let idle = Route::read(&core)?;
        core.set_started_at(Some(std::time::Instant::now()));
        assert!(Route::read(&core).is_err());
        core.set_confirmed_runtime_config(Some(String::new()));
        let start = Route::read(&core)?;
        core.set_last_proxy_endpoint(Some(ProxyEndpoint::http(12345)));
        let reported = Route::read(&core)?;
        assert!(reported != start);
        core.set_confirmed_runtime_config(Some(String::new()));
        assert!(reported != Route::read(&core)?);
        core.mark_runtime_reload_unconfirmed();
        assert!(Route::read(&core).is_err());
        core.set_started_at(None);
        assert!(Route::read(&core)? != idle);
        Ok(())
    }
}
