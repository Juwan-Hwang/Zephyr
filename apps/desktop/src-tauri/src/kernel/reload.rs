//! One adapter-driven reload path. The caller keeps its locks, timeouts,
//! listener confirmation and rollback policy across the transport operation.
use super::supervisor::pool::PendingPool;
use super::{control::ClashApi, preflight::CheckedConfig};
use zephyr_kernel::{ClashRequest, Kernel, Platform, ReloadCause, ReloadPlan};

/// All three PUT transports converge here before publishing their revision.
/// Prism may call synchronously on a runtime thread, so isolate blocking HTTP.
#[cfg(target_os = "linux")]
pub(crate) fn confirm_device(
    state: &crate::core_manager::CoreState,
    port: u16,
    secret: &str,
    instance: Option<std::time::Instant>,
    revision: Option<u64>,
) -> bool {
    if revision.is_none() || !super::guard::pending() {
        return true;
    }
    let current = |core: &crate::core_manager::CoreData| {
        instance.is_some()
            && core.started_at() == instance
            && core.last_port() == Some(port)
            && core.last_secret() == secret
            && core.accepts_revision(revision)
            && !core.runtime_reload_unconfirmed()
    };
    let snapshot = || {
        let core = state.0.lock().ok()?;
        current(&core).then_some((core.run_ref()?, core.process()?.identity()?))
    };
    let bound = rebind_device(
        snapshot,
        || {
            std::thread::scope(|scope| {
                scope
                    .spawn(|| crate::prism::pipeline::confirmed_tun_enabled(port, secret))
                    .join()
                    .ok()
                    .flatten()
            })
        },
        |enabled, (_, owner)| super::guard::sync_device(enabled, Some(owner)).is_ok(),
    );
    if !bound {
        if let Ok(mut core) = state.0.lock() {
            if current(&core) {
                core.mark_runtime_reload_unconfirmed();
            }
        }
    }
    bound
}

#[cfg(target_os = "linux")]
fn rebind_device<T: Copy + Eq>(
    snapshot: impl Fn() -> Option<T>,
    read: impl FnOnce() -> Option<bool>,
    bind: impl FnOnce(bool, T) -> bool,
) -> bool {
    let Some(owner) = snapshot() else {
        return false;
    };
    let actual = read();
    // An unreadable device must not inherit the last interface exception.
    snapshot() == Some(owner)
        && bind(actual.unwrap_or(false), owner)
        && actual.is_some()
        && snapshot() == Some(owner)
}

#[cfg(any(windows, target_os = "macos", test))]
fn ordinary_slot(core: &crate::core_manager::CoreData, endpoint: Option<(u16, &str)>) -> bool {
    if core.extension_session().is_some()
        || core.runtime_reload_unconfirmed()
        || core.runtime_facts().tun_enabled.confirmed() == Some(true)
    {
        return false;
    }
    let Some(run) = core.run_ref() else {
        return endpoint.is_none()
            && core.process().is_none()
            && core.started_at().is_none()
            && core.last_port().is_none();
    };
    core.kernel() == Kernel::default().kind()
        && core.started_at().is_some()
        && core.instance_revision() == run.instance
        && core.last_port().is_some_and(|port| port != 0)
        && !core.last_secret().is_empty()
        && endpoint.is_none_or(|(port, secret)| {
            core.last_port() == Some(port) && core.last_secret() == secret
        })
        && core.process().is_some_and(|child| child.local_writer(run))
}

/// Check the parsed candidate, not the preferences that preceded a script.
/// An ambiguous scalar must not be interpreted as disabled by the host and
/// then as enabled by the kernel's YAML decoder.
#[cfg(any(windows, target_os = "macos", target_os = "linux", test))]
pub(crate) fn require_closed_device(yaml: &serde_yaml::Value) -> Result<(), String> {
    use crate::config_manager::merged_entry;
    if let Some(tun) = merged_entry(yaml, "tun", 0) {
        if !tun.is_mapping()
            || merged_entry(tun, "enable", 0).is_some_and(|flag| flag.as_bool() != Some(false))
        {
            return Err("TUN requires a prepared device handoff".to_owned());
        }
    }
    Ok(())
}

/// Called under runtime writer or lifecycle ownership. Synchronous Prism
/// must not wait for a lifecycle lock here. A trial owns both files until
/// publication, even when its new foreground process is already local.
#[cfg(any(windows, target_os = "macos"))]
pub(crate) fn require_ordinary_writer(
    app: &tauri::AppHandle,
    endpoint: Option<(u16, &str)>,
) -> Result<(), String> {
    use tauri::Manager as _;
    super::prepared::native::startup::require_ordinary(app)?;
    app.state::<crate::core_manager::CoreState>()
        .0
        .try_lock()
        .is_ok_and(|core| ordinary_slot(&core, endpoint))
        .then_some(())
        .ok_or_else(|| "Runtime write requires a confirmed local core".to_owned())
}

/// Prepare before dispatch. A failure here means nothing has been sent.
/// Once dispatched, callers need the original transport error to distinguish
/// a failed connection from a lost response to a possibly applied request.
pub(crate) struct ReloadExecutor<'a> {
    api: ClashApi<'a>,
    request: ClashRequest,
    pool: PendingPool,
}

impl<'a> ReloadExecutor<'a> {
    const MAX_HTTP_STATUS_LINE: usize = 8192;

    pub(crate) fn prepare(
        app: &tauri::AppHandle,
        dns: &super::state::EffectiveDns,
        port: u16,
        secret: &'a str,
        cause: ReloadCause,
        config: &CheckedConfig<'_>,
    ) -> Result<Self, String> {
        #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
        super::supervisor::federation::require_standalone(app)?;
        #[cfg(any(windows, target_os = "macos"))]
        require_ordinary_writer(app, Some((port, secret)))?;
        #[cfg(target_os = "linux")]
        super::guard::check_reload(app, config.opens_device)?;
        let mut executor = Self::request(port, secret, cause, config)?;
        executor.pool = PendingPool::prepare(
            app,
            port,
            secret,
            config.projected_dns()?.as_ref().unwrap_or(dns),
        )?;
        Ok(executor)
    }

    fn request(
        port: u16,
        secret: &'a str,
        cause: ReloadCause,
        config: &CheckedConfig<'_>,
    ) -> Result<Self, String> {
        let kernel = Kernel::default();
        // ApiReplace is non-disruptive and runs immediately for every cause.
        let request = match kernel.reload_plan(Platform::current()) {
            ReloadPlan::ApiReplace => kernel
                .clash_dialect()
                .and_then(|dialect| dialect.put_configs(config.source()))
                .ok_or_else(|| format!("Kernel does not support {cause:?} reload"))?,
        };
        Ok(Self {
            pool: PendingPool::default(),
            api: ClashApi::new(port, secret),
            request,
        })
    }

    pub(crate) async fn reload(
        self,
        client: &reqwest::Client,
    ) -> reqwest::Result<reqwest::Response> {
        let pool = self.pool.dispatch();
        let result = self.api.request(client, &self.request).send().await;
        pool.resolve(
            result.as_ref().is_ok_and(|r| r.status().is_success()),
            result
                .as_ref()
                .is_err_and(|e| !crate::config_manager::reload_may_still_land(e)),
        );
        result
    }

    pub(crate) fn reload_sync(
        self,
        client: &reqwest::blocking::Client,
    ) -> reqwest::Result<reqwest::blocking::Response> {
        let pool = self.pool.dispatch();
        let result = self.api.request_blocking(client, &self.request).send();
        pool.resolve(
            result.as_ref().is_ok_and(|r| r.status().is_success()),
            result
                .as_ref()
                .is_err_and(|e| !crate::config_manager::reload_may_still_land(e)),
        );
        result
    }

    /// Establish the connection before publishing a candidate, without sending it.
    pub(crate) fn connect_reload(port: u16) -> Result<std::net::TcpStream, String> {
        let stream = std::net::TcpStream::connect_timeout(
            &std::net::SocketAddr::from(([127, 0, 0, 1], port)),
            std::time::Duration::from_secs(2),
        )
        .map_err(|error| format!("Reload could not reach the core before dispatch: {error}"))?;
        stream
            .set_read_timeout(Some(std::time::Duration::from_secs(5)))
            .ok();
        stream
            .set_write_timeout(Some(std::time::Duration::from_secs(5)))
            .ok();
        Ok(stream)
    }

    /// Synchronous HTTP PUT on the prepared local connection. Once the file has
    /// been saved, transport failure means an unknown reload rather than a
    /// failed file write, so extension callers still update their saved output.
    pub(crate) fn reload_blocking(self, mut stream: std::net::TcpStream) -> Option<u16> {
        use std::io::{Read as _, Write as _};
        let put = self.request;
        let path = put.path_and_query();
        let method = put.method.as_str();
        let body = put.body?.to_string();
        let port = self.api.port;
        let auth_header = self.api.authorization();
        let request = format!(
            "{method} {path} HTTP/1.1\r\n\
             Host: 127.0.0.1:{port}\r\n\
             Content-Type: application/json\r\n\
             Content-Length: {}\r\n\
             Connection: close\r\n\
             {auth_header}\
             \r\n\
             {body}",
            body.len()
        );

        let pool = self.pool.dispatch();
        if stream.write_all(request.as_bytes()).is_err() {
            return None;
        }

        // Read response status line (first line only)
        let mut buf = [0u8; 256];
        let mut response = Vec::new();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() || response.len() >= Self::MAX_HTTP_STATUS_LINE + 2 {
                return None;
            }
            stream.set_read_timeout(Some(remaining)).ok()?;
            match stream.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => response.extend_from_slice(buf.get(..n).unwrap_or_default()),
            }
            // Stop after we have the status line
            if response.windows(2).any(|w| w == b"\r\n") {
                break;
            }
        }

        let status = Self::parse_http_status(&response);
        pool.resolve(
            status.is_some_and(crate::network_coordinator::is_http_success),
            false,
        );
        status
    }

    fn parse_http_status(response: &[u8]) -> Option<u16> {
        // A truncated status line cannot confirm whether a reload completed.
        let end = response.windows(2).position(|pair| pair == b"\r\n")?;
        if end > Self::MAX_HTTP_STATUS_LINE {
            return None;
        }
        let line = std::str::from_utf8(response.get(..end)?).ok()?;
        if line.contains(['\r', '\n']) {
            return None;
        }
        // Reject malformed status lines: require exactly "HTTP/<digit>.<digit>".
        // This rejects "HTTP/ 200 OK", "HTTP/nonsense 200 OK", "HTTP/1.",
        // "HTTP/1.1junk", etc.
        let mut parts = line.split_whitespace();
        let version = parts.next().unwrap_or("");
        let vb = version.as_bytes();
        if !(version.starts_with("HTTP/")
            && vb.len() == 8
            && vb.get(5).is_some_and(u8::is_ascii_digit)
            && vb.get(6) == Some(&b'.')
            && vb.get(7).is_some_and(u8::is_ascii_digit))
        {
            return None;
        }
        parts.next().and_then(|tok| {
            // Reject malformed status tokens: the token must be exactly
            // three ASCII digits (e.g. "204", not "0200" or "7").
            if tok.len() == 3 && tok.bytes().all(|b| b.is_ascii_digit()) {
                tok.parse::<u16>().ok()
            } else {
                None
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn protected_reload_rebinds_even_when_enable_is_unchanged() {
        use std::cell::Cell;
        let generation = Cell::new(1);
        let snapshot = || Some(generation.get());
        let index = Cell::new(None);
        for (enabled, fresh) in [(true, 5), (true, 9), (false, 0), (true, 12)] {
            assert!(rebind_device(
                snapshot,
                || Some(enabled),
                |active, owner| {
                    assert_eq!(owner, 1);
                    index.set(active.then_some(fresh));
                    true
                }
            ));
            assert_eq!(index.get(), enabled.then_some(fresh));
        }
        assert!(!rebind_device(snapshot, || Some(true), |_, _| false));
        assert!(!rebind_device(
            snapshot,
            || None,
            |active, _| {
                assert!(!active);
                true
            }
        ));
        assert!(!rebind_device(
            snapshot,
            || {
                generation.set(2);
                Some(true)
            },
            |_, _| panic!("retired device")
        ));
    }

    #[test]
    fn ordinary_reload_cannot_open_a_device_through_overrides() -> Result<(), serde_yaml::Error> {
        for text in [
            "tun: {enable: true}",
            "<<: {tun: {enable: true}}",
            "tun: {<<: [{enable: true}]}",
            "tun: {enable: yes}",
            "tun: {enable: 'true'}",
            "tun: [true]",
        ] {
            assert!(require_closed_device(&serde_yaml::from_str(text)?).is_err());
        }
        for text in [
            "mode: rule",
            "tun: {stack: system}",
            "tun: {<<: {enable: true}, enable: false}",
        ] {
            assert!(require_closed_device(&serde_yaml::from_str(text)?).is_ok());
        }
        Ok(())
    }

    #[test]
    fn only_a_fully_idle_slot_allows_offline_edits_and_never_dispatch() {
        let mut core = crate::core_manager::CoreData::new();
        assert!(ordinary_slot(&core, None));
        assert!(!ordinary_slot(&core, Some((9090, "test"))));
        core.set_last_port(Some(9090));
        assert!(!ordinary_slot(&core, None));
        core.set_last_port(None);
        core.set_started_at(Some(std::time::Instant::now()));
        assert!(!ordinary_slot(&core, None));
        core.set_started_at(None);
        core.mark_runtime_reload_unconfirmed();
        assert!(!ordinary_slot(&core, None));
    }

    #[test]
    fn reload_confirmation_requires_a_complete_http_status_line() {
        let oversized = format!(
            "HTTP/1.1 204 {}\r\n",
            "x".repeat(ReloadExecutor::MAX_HTTP_STATUS_LINE)
        );
        assert_eq!(
            ReloadExecutor::parse_http_status(oversized.as_bytes()),
            None
        );
        assert_eq!(
            ReloadExecutor::parse_http_status(b"HTTP/1.1 204 No Content\r\n\r\n"),
            Some(204)
        );
        for response in [
            "HTTP/1.1 204",
            "HTTP/1.1 204 No Content\r",
            "HTTP/1.1 204 No Content\n",
            "HTTP/nonsense 204 No Content\r\n",
            "HTTP/1.1 0204 No Content\r\n",
            "HTTP/1.1 204 No Content\nX-Test: value\r\n",
            "HTTP/1.1 204 No Content\rX-Test: value\r\n",
        ] {
            assert_eq!(ReloadExecutor::parse_http_status(response.as_bytes()), None);
        }
    }

    #[test]
    fn preconnected_reload_sends_exactly_the_file_request() -> Result<(), Box<dyn std::error::Error>>
    {
        use crate::kernel::preflight::Preflight;
        use std::io::{Read as _, Write as _};
        use zephyr_kernel::{Canonical, ReloadSource};

        for (secret, auth) in [("", ""), ("test", "Authorization: Bearer test\r\n")] {
            let listener = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))?;
            let port = listener.local_addr()?.port();
            let source = ReloadSource::File(std::path::Path::new("core/run_config.yaml"));
            let (candidate, _) = Preflight::run(source, Canonical::Text("mode: rule"))?;
            let request = ReloadExecutor::request(port, secret, ReloadCause::Prism, &candidate)?;
            let stream = ReloadExecutor::connect_reload(port)?;
            let (mut peer, _) = listener.accept()?;
            peer.set_read_timeout(Some(std::time::Duration::from_secs(3)))?;
            peer.set_nonblocking(true)?;
            assert!(peer
                .peek(&mut [0])
                .is_err_and(|e| e.kind() == std::io::ErrorKind::WouldBlock));
            peer.set_nonblocking(false)?;
            let server = std::thread::spawn(move || -> std::io::Result<Vec<u8>> {
                let body = br#"{"path":"core/run_config.yaml"}"#;
                let mut data = Vec::new();
                while !data.ends_with(body) && data.len() < 1024 {
                    let mut chunk = [0; 128];
                    let count = peer.read(&mut chunk)?;
                    if count == 0 {
                        break;
                    }
                    data.extend_from_slice(chunk.get(..count).unwrap_or_default());
                }
                peer.write_all(b"HTTP/1.1 204 No Content\r\n\r\n")?;
                Ok(data)
            });
            let code = request.reload_blocking(stream);
            let bytes = server
                .join()
                .map_err(|_panic| "local receiver panicked")??;
            let body = r#"{"path":"core/run_config.yaml"}"#;
            let expected = format!("PUT /configs?force=true HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n{auth}\r\n{body}", body.len());
            assert_eq!(bytes, expected.as_bytes());
            assert_eq!(code, Some(204));
        }
        Ok(())
    }
}
