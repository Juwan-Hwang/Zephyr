//! Bind preparation traffic to a confirmed generation. Only the ordinary
//! authenticated controller can supply a proxy endpoint for a retry.
use super::{fetch_dependency, DependencyError, DependencyRoute, Failure, FakeIpRanges, Policy};
use crate::{
    core_manager::{
        core::{subscription::reserve_normal_download, ProxyEndpoint},
        CoreData, CoreState,
    },
    kernel::state::RunRef,
};
use sha2::{Digest as _, Sha256};
use std::{collections::BTreeSet, path::PathBuf};
use tauri::{AppHandle, Manager as _};
use tokio::time::Instant;

#[derive(Clone, Copy, PartialEq, Eq)]
struct Route {
    instance: u64,
    run: Option<RunRef>,
    endpoint: Option<ProxyEndpoint>,
}

impl Route {
    fn read(core: &CoreData) -> Result<Self, Failure> {
        let run = core.run_ref();
        if core.runtime_reload_unconfirmed() || core.started_at().is_some() != run.is_some() {
            return Err(Failure::StaleRun);
        }
        Ok(Self {
            instance: core.instance_revision(),
            run,
            endpoint: run.and_then(|_| core.last_proxy_endpoint()),
        })
    }
}

pub(super) struct Runtime {
    app: AppHandle,
    route: Route,
}

impl Runtime {
    pub(super) const fn running(&self) -> bool {
        self.route.run.is_some() && self.route.endpoint.is_some()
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
    ) -> Result<Result<Vec<u8>, DependencyError>, Failure> {
        let lease = reserve_normal_download(&self.app)
            .await
            .map_err(|_e| Failure::Busy)?;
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
        let result = fetch_dependency(
            Some(&self.app),
            url,
            DependencyRoute::Proxy(endpoint),
            deadline,
            ranges,
        )
        .await;
        drop(lease);
        Ok(result)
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
        let text = core.confirmed_runtime_config().map(str::to_owned);
        drop(core);
        if let Some(config) = &text {
            serde_yaml::from_str::<serde_yaml::Mapping>(config).map_err(|_e| Failure::StaleRun)?;
        }
        let mut policy = Self::new(profile, home, files, private, text.as_deref());
        let mut scope = Sha256::new();
        scope.update(policy.scope);
        scope.update(route.instance.to_be_bytes());
        if let Some(run) = route.run {
            scope.update(run.session.as_bytes());
            scope.update(run.apply.to_be_bytes());
        }
        policy.scope = scope.finalize().into();
        policy.runtime = Some(Runtime {
            app: app.clone(),
            route,
        });
        Ok(policy)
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
