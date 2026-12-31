//! Shared pipeline for executing scripts with config write-back and hot-reload.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;
use zephyr_kernel::control::RuntimeFacts;

use clash_prism_script::{ScriptContext, ScriptRuntime};
use serde_json::json;

use tauri::AppHandle;
use tauri::Manager as _;

use crate::core_manager::core::secure_io::write_file_secure_atomic;
use crate::core_manager::ensure_app_storage;
use crate::kernel::state::{AcceptedText, ProfileSource};
use crate::prism::PrismState;
use crate::CoreState;

/// Global mutex that serializes all `run_config.yaml` read-modify-write operations.
/// This prevents "lost update" race conditions when multiple override executions
/// or profile switches occur concurrently.
pub(crate) static RUN_CONFIG_LOCK: Mutex<()> = Mutex::new(());

/// Number of core starts or settings reloads in progress (see [`CoreStartGuard`]).
/// A Prism write that lands while a start is replacing `run_config.yaml`
/// would re-write the file with the previous run's port/secret and fail
/// the startup health check — the new core reads the old secret while
/// the check presents the new one. Both `hot_reload_target` and the
/// Prism host's apply path fail closed while this is non-zero; the
/// caller retries once the start has published the new child. A
/// counter (not a bool) so two overlapping starts cannot clear each
/// other's flag.
static CORE_START_COUNT: AtomicUsize = AtomicUsize::new(0);

/// Whether a core start/restart or settings reload is currently in progress.
pub(crate) fn core_start_in_progress() -> bool {
    CORE_START_COUNT.load(Ordering::SeqCst) > 0
}

/// RAII guard: mark a core start in progress from `select_runtime_config`
/// writing the new `run_config.yaml` until the new child is published in
/// core state. Cleared on drop, so every failure path releases it too.
/// The guard only gates `hot_reload_target` and the Prism host's apply
/// path — a refused reload errors and its caller retries.
/// Settings reloads also retain this gate across their async request, so no
/// writer changes the candidate before the core has finished reading it.
#[must_use]
pub(crate) struct CoreStartGuard;

impl CoreStartGuard {
    pub(crate) fn acquire() -> Self {
        CORE_START_COUNT.fetch_add(1, Ordering::SeqCst);
        crate::speed_test::lookup_exit_ip_cancel();
        crate::speed_test::speed_test_cancel(None);
        Self
    }
}

impl Drop for CoreStartGuard {
    fn drop(&mut self) {
        crate::speed_test::lookup_exit_ip_cancel();
        crate::speed_test::speed_test_cancel(None);
        CORE_START_COUNT.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Serializes one reload-and-reconcile sequence against the next.
///
/// The epoch a reconciliation acts on is snapshotted when its sequence
/// starts, and any publish in between voids it — by design, so a stale
/// result never overwrites a newer one. Without this lock two sequences
/// overlap freely: the later override's write and reload can complete
/// while the earlier sequence is still confirming, and when the earlier
/// one then publishes, the later one's snapshot is already stale, so
/// its confirmed result is discarded and the tray keeps the earlier
/// state until some unrelated change reconciles again. Holding the
/// sequence end to end means a later sequence snapshots the generation
/// only after the earlier one has published, so its result stands.
static RELOAD_RECONCILE_LOCK: Mutex<()> = Mutex::new(());

/// Hold one reload-and-reconcile sequence (see `RELOAD_RECONCILE_LOCK`)
/// from its generation snapshot through its reconciliation. The Prism
/// host path reloads on its own instead of going through
/// `trigger_hot_reload_and_reconcile_tun`, so it takes the same lock
/// through this accessor on its apply thread, from its snapshot and
/// reload through the confirmation thread it joins: an unserialized
/// host sequence overlapping a pipeline one voids one side's confirmed
/// result exactly like two overlapping pipeline sequences would. The
/// lock is never held across the tray repaint a reconciliation calls
/// for (see `reconcile_tun_with_core`).
pub(crate) fn acquire_reload_reconcile_lock() -> std::sync::MutexGuard<'static, ()> {
    RELOAD_RECONCILE_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

// Use eprintln for logging since tracing is not available in this crate
macro_rules! log_error {
    ($($arg:tt)*) => { emit_error!(Prism, PRISM_SCRIPT_EXEC_FAILED, $($arg)*) };
}
macro_rules! log_info {
    ($($arg:tt)*) => { emit_info!(Prism, PRISM_SCRIPT_INFO, $($arg)*) };
}

/// Result of executing a script with write-back.
#[derive(Debug, Clone)]
pub struct PipelineResult {
    pub success: bool,
    pub error: Option<String>,
    pub duration_us: u64,
    pub config_modified: bool,
    pub logs: Vec<LogEntry>,
    pub patches: Vec<PatchInfo>,
    pub reload: Option<PipelineReload>,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct PipelineReload {
    pub reloaded: bool,
    pub uncertain: bool,
    pub error: Option<String>,
}

fn record_pipeline_reload(result: &mut PipelineResult, outcome: &Result<bool, ReloadError>) {
    result.reload = Some(match outcome {
        Ok(reloaded) => PipelineReload {
            reloaded: *reloaded,
            uncertain: false,
            error: None,
        },
        Err(error) if error.shutdown_skipped => PipelineReload {
            reloaded: false,
            uncertain: false,
            error: None,
        },
        Err(error) => PipelineReload {
            reloaded: false,
            uncertain: !error.rejected,
            error: Some(error.message.clone()),
        },
    });
    if let Err(error) = outcome {
        if error.shutdown_skipped {
            result.logs.push(LogEntry {
                level: "Info".to_owned(),
                message: error.message.clone(),
            });
        } else {
            result.logs.push(LogEntry {
                level: "Error".to_owned(),
                message: format!(
                    "Script changes were saved; runtime confirmation was not completed: {}",
                    error.message
                ),
            });
        }
    }
}

/// Log entry from script execution.
#[derive(Debug, Clone)]
pub struct LogEntry {
    pub level: String,
    pub message: String,
}

/// Patch info from script execution.
#[derive(Debug, Clone)]
pub struct PatchInfo {
    pub op: String,
    pub path: String,
}

/// The running core's controller endpoint (port and secret), if a core
/// is currently running: `None` when it is stopped. Still refuses
/// while a core start is in progress, for the same reason as
/// `hot_reload_target` — the start is replacing `run_config.yaml`
/// with fresh credentials, and writing the previous run's port/secret
/// would fail the startup health check. Unlike `hot_reload_target`,
/// a stopped core is not an error here: callers that only need the
/// endpoint to re-inject credentials (like `write_running_config`)
/// skip the injection instead, and the next start writes fresh
/// credentials.
fn running_core_endpoint(app: &AppHandle) -> Result<Option<(u16, String)>, String> {
    // Fail closed while a core start is in progress: the start is
    // replacing `run_config.yaml` with fresh credentials (see
    // `CORE_START_COUNT`) — a write here would re-write the file with
    // the previous run's port/secret and fail the startup health check.
    if core_start_in_progress() {
        return Err(
            "Hot reload refused: a core start or configuration reload is in progress".to_owned(),
        );
    }
    let core_state = app.state::<CoreState>();
    let lock = core_state
        .0
        .lock()
        .map_err(|e| format!("Lock failed: {e}"))?;
    Ok(lock
        .last_port()
        .map(|port| (port, lock.last_secret().to_owned())))
}

/// The endpoint a hot reload talks to: the running core's port and secret,
/// plus the `run_config.yaml` path the reload asks it to load.
fn hot_reload_target(app: &AppHandle) -> Result<(u16, String, String), String> {
    // Fail closed while the core has not published its controller
    // yet (first start, before the health check passes): falling
    // back to 9090 / a stale secret here would write the prepared
    // credentials away and fail the startup health check.
    let Some((port, secret)) = running_core_endpoint(app)? else {
        return Err(
            "Hot reload refused: the core has not published its controller port yet".to_owned(),
        );
    };

    let paths = ensure_app_storage(app)?;
    let run_config_path_str = paths
        .core_dir
        .join("run_config.yaml")
        .to_string_lossy()
        .to_string();
    Ok((port, secret, run_config_path_str))
}

/// Distinguish a rejected request from a missing answer after sending it.
#[derive(Debug)]
pub(super) struct ReloadError {
    pub message: String,
    /// False only when a sent request has no trustworthy HTTP response.
    pub rejected: bool,
    /// True when the reload was intentionally skipped because the app is shutting down.
    pub shutdown_skipped: bool,
}

impl ReloadError {
    const fn not_applied(message: String) -> Self {
        Self {
            message,
            rejected: true,
            shutdown_skipped: false,
        }
    }

    fn shutdown_skipped() -> Self {
        Self {
            message: "Reload skipped: application is shutting down".to_owned(),
            rejected: true,
            shutdown_skipped: true,
        }
    }
}

impl std::fmt::Display for ReloadError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}", self.message)
    }
}

/// Dispatch a checked reload through the adapter on a blocking thread.
fn send_hot_reload(
    app: &AppHandle,
    port: u16,
    secret: &str,
    run_config_path: &str,
    revision: u64,
) -> Result<(), ReloadError> {
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(10))
        .no_proxy()
        .build()
        .map_err(|e| ReloadError::not_applied(format!("HTTP client error: {e}")))?;
    let config = std::fs::read_to_string(run_config_path).ok();
    #[cfg(any(windows, target_os = "macos"))]
    let mut listener = {
        let text = config
            .as_deref()
            .ok_or_else(|| ReloadError::not_applied("Cannot read runtime candidate".to_owned()))?;
        let yaml = serde_yaml::from_str(text).map_err(|_parse| {
            ReloadError::not_applied("Cannot verify runtime candidate".to_owned())
        })?;
        crate::kernel::reload::require_closed_device(&yaml).map_err(ReloadError::not_applied)?;
        crate::speed_test::route_with_base(&yaml, Some(text))
    };
    #[cfg(not(any(windows, target_os = "macos")))]
    let mut listener = config
        .as_deref()
        .map(crate::speed_test::route_from_config)
        .unwrap_or_default();
    let (checked, report) = crate::kernel::preflight::Preflight::run(
        zephyr_kernel::ReloadSource::File(std::path::Path::new(run_config_path)),
        zephyr_kernel::Canonical::Text(config.as_deref().unwrap_or_default()),
    )
    .map_err(ReloadError::not_applied)?;
    attach_rebuild_source(&mut listener, profile_input(app).as_ref());
    listener.revision = Some(revision);
    listener.report = report;
    let executor = crate::kernel::reload::ReloadExecutor::prepare(
        app,
        &listener.dns,
        port,
        secret,
        zephyr_kernel::ReloadCause::Prism,
        &checked,
    )
    .map_err(ReloadError::not_applied)?;
    listener.set_projection(checked.into_projection());
    let diagnostics = crate::speed_test::ReloadGuard::acquire();
    let requested_instance = {
        let state = app.state::<CoreState>();
        let core = crate::backend_event::lock_best_effort(&state.0);
        (core.last_port() == Some(port) && core.last_secret() == secret)
            .then(|| core.started_at())
            .flatten()
    };
    if app
        .try_state::<crate::network_coordinator::NetworkCoordinatorHandle>()
        .is_some_and(|c| c.is_shutdown())
    {
        drop(diagnostics);
        return Err(ReloadError::shutdown_skipped());
    }
    let sent = executor.reload_sync(&client);
    let resp = match sent {
        Ok(response) => response,
        Err(error) => {
            if !crate::config_manager::reload_may_still_land(&error) {
                return Err(ReloadError::not_applied(format!(
                    "Reload could not reach the core: {error}"
                )));
            }
            crate::speed_test::reconcile_unknown_listener(
                app,
                listener.group_owned,
                requested_instance,
            );
            drop(diagnostics);
            crate::speed_test::notify_reloaded(app);
            return Err(ReloadError {
                message: format!("Reload outcome unknown: {error}"),
                rejected: false,
                shutdown_skipped: false,
            });
        }
    };
    if resp.status().is_success() {
        let confirmed =
            crate::speed_test::confirm_listener(app, listener, port, secret, requested_instance);
        drop(diagnostics);
        crate::speed_test::notify_reloaded(app);
        if !confirmed {
            return Err(ReloadError {
                message: "Reload confirmation was retired or remains unconfirmed; check the current core before retrying"
                    .to_owned(),
                rejected: false,
                shutdown_skipped: false,
            });
        }
        log_info!("[hot-reload] Success: {}", resp.status());
        Ok(())
    } else {
        Err(ReloadError::not_applied(format!(
            "Failed: {}",
            resp.status()
        )))
    }
}

/// Trigger a hot-reload request to Mihomo via its REST API.
///
/// Standalone blocking entry point; callers that already hold the config lock
/// use `reload_prepared_locked` to keep their write and reload in one turn.
pub fn trigger_hot_reload(state: &PrismState) -> Result<(), String> {
    let _config = RUN_CONFIG_LOCK
        .lock()
        .map_err(|error| format!("Run config lock poisoned: {error}"))?;
    let _sequence = acquire_reload_reconcile_lock();
    let (port, secret, path) = hot_reload_target(&state.app)?;
    send_hot_reload(
        &state.app,
        port,
        &secret,
        &path,
        crate::config_manager::next_reload_revision(),
    )
    .map_err(|error| error.message)
}

/// Ask the running core which `tun.enable` it has actually applied.
///
/// `GET /configs` reports the config Mihomo is running, so this is the
/// confirmation the TUN toggle flows already wait for before recording a
/// state. Returns `None` when the core cannot be asked or its answer does
/// not carry the flag. Blocking: call it from a background thread.
///
/// The ask is retried a few times with a short pause: this confirmation
/// runs right after a reload the core already accepted, and a single
/// transient failure there would otherwise record nothing, leaving the
/// tray showing the pre-reload state for a core that runs the new one.
/// The file alone never vouches for the core, so the retry asks the core
/// again instead of falling back to it.
pub(crate) fn confirmed_tun_enabled(port: u16, secret: &str) -> Option<bool> {
    confirmed_core_configs(port, secret)
        .as_ref()
        .and_then(tun_enable_of)
}

fn tun_enable_of(configs: &serde_json::Value) -> Option<bool> {
    configs
        .get("tun")
        .and_then(|tun| tun.get("enable"))
        .and_then(serde_json::Value::as_bool)
}

/// The running core's `GET /configs` answer, asked as
/// [`confirmed_tun_enabled`] asks it: retried until it carries the applied
/// `tun.enable`. An answer without it is still returned once the retries
/// run out (its listener is recorded all the same); only `None` when the
/// core gave no readable answer. Blocking: call it from a background thread.
fn confirmed_core_configs(port: u16, secret: &str) -> Option<serde_json::Value> {
    let client = core_configs_client(Duration::from_secs(5))?;
    let mut answered = None;
    for attempt in 0..3 {
        if attempt > 0 {
            thread::sleep(Duration::from_millis(250));
        }
        let Some(body) = ask_core_configs(&client, port, secret) else {
            continue;
        };
        if tun_enable_of(&body).is_some() {
            return Some(body);
        }
        answered = Some(body);
    }
    answered
}

fn core_configs_client(timeout: Duration) -> Option<reqwest::blocking::Client> {
    reqwest::blocking::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(timeout)
        .no_proxy()
        .build()
        .ok()
}

/// One `GET /configs` to the running core; `None` without a readable answer.
fn ask_core_configs(
    client: &reqwest::blocking::Client,
    port: u16,
    secret: &str,
) -> Option<serde_json::Value> {
    let resp = crate::kernel::control::ClashApi::new(port, secret)
        .request_blocking(client, &zephyr_kernel::ClashRequest::get_configs())
        .send()
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    resp.json::<serde_json::Value>().ok()
}

/// The reload may have moved or removed the proxy listener (a profile that
/// changed its own `mixed-port`): the tray's system-proxy toggle and Copy
/// Proxy Env read the recorded endpoint, so record the one the reloaded
/// core reports, as a config update does, or, when it never answers, the one
/// in the run config it loaded ([`reloaded_endpoint`]). Only for the core the
/// reload went to (`core_instance`, its start time before the reload).
fn record_reloaded_endpoint(
    app: &AppHandle,
    core_instance: Option<std::time::Instant>,
    revision: u64,
    confirmed: Option<&serde_json::Value>,
    run_config_path: &str,
) {
    if let Some(facts) = reloaded_endpoint(confirmed, run_config_path) {
        crate::config_manager::record_reloaded_endpoint(app, core_instance, revision, facts);
    }
}

/// A reload whose outcome is unknown (no answer in time, or an accepted one
/// left unconfirmed) can still have moved the listener: record the one the
/// core reports now, as a config update does. When it does not answer, the
/// old record stays; the run config is not proof the core loaded it.
/// Asked once, briefly: the core just left a reload unanswered, and the
/// caller still holds `RUN_CONFIG_LOCK`, which config saves wait on.
fn record_reported_endpoint(
    app: &AppHandle,
    core_instance: Option<std::time::Instant>,
    revision: u64,
    port: u16,
    secret: &str,
) {
    let reported = core_configs_client(Duration::from_secs(2))
        .and_then(|client| ask_core_configs(&client, port, secret));
    if let Some(facts) = reported
        .as_ref()
        .and_then(crate::config_manager::reported_facts)
    {
        crate::config_manager::record_reloaded_endpoint(app, core_instance, revision, facts);
    }
}

/// The listener a reload the core accepted leaves: the one the core reports,
/// or, when it gave no readable answer, the one in the run config it was told
/// to load. Read while the caller still holds `RUN_CONFIG_LOCK`, so no later
/// write has changed the file. `None` when neither can be read.
fn reloaded_endpoint(
    confirmed: Option<&serde_json::Value>,
    run_config_path: &str,
) -> Option<RuntimeFacts> {
    if let Some(answer) = confirmed {
        return crate::config_manager::reported_facts(answer);
    }
    let text = std::fs::read_to_string(run_config_path).ok()?;
    let yaml = serde_yaml::from_str::<serde_yaml::Value>(&text).ok()?;
    Some(RuntimeFacts::expected(
        crate::core_manager::core::core_process::extract_configured_proxy_endpoint_from_yaml(&yaml),
    ))
}

/// The start time of the core running now, to tell it from a later one.
fn running_core_instance(app: &AppHandle) -> Option<std::time::Instant> {
    crate::backend_event::lock_best_effort(&app.state::<CoreState>().0).started_at()
}

/// Hot-reload, then reconcile the live TUN state with the core.
///
/// Like [`trigger_hot_reload`], but once Mihomo accepts the reload the
/// thread asks the core which `tun.enable` it applied and hands that
/// confirmed value to
/// [`reconcile_tun_with_core`](crate::core_manager::core::tun_manager::reconcile_tun_with_core).
/// A reload the core refuses — or whose outcome cannot be confirmed —
/// leaves the live TUN state exactly as it was: the value sitting in
/// `run_config.yaml` alone is never enough to change what the tray
/// reports. The reconciliation only updates the in-memory live state;
/// the saved `tun_enabled` preference is the user's own choice, and an
/// override never rewrites it.
/// Why a hot reload must be skipped after a successful write, if it
/// must: with the core stopped there is no endpoint to reload, and
/// with a start in progress the core is not up yet — in both cases
/// the written config is still saved, and the reload is skipped
/// instead of failing the whole pipeline (and dropping its result)
/// after the write already succeeded. The error arm tells the two
/// causes `running_core_endpoint` can report apart — a start in
/// progress, or a poisoned core-state lock — instead of assuming a
/// start began in between: poison can also occur between the write's
/// endpoint read and this call, and a poisoned mutex stays poisoned.
/// Note the stopped and starting cases are temporary, not promises:
/// the next start regenerates `run_config.yaml` from the profile and
/// discards the edit, so the script has to run again after startup.
/// Returns the log line to record when the reload is skipped, or
/// `None` when it should run. `hot_reload_target` itself stays
/// fail-closed: this only gates the call.
pub(super) fn skipped_reload_reason(state: &PrismState) -> Option<&'static str> {
    match running_core_endpoint(&state.app) {
        Ok(Some(_)) => None,
        Ok(None) => Some(
            "Core is stopped: config saved, not reloaded. The edit applies to the runtime file only and is lost at the next start — run the script again after startup.",
        ),
        Err(_) => {
            if core_start_in_progress() {
                Some("Core start or configuration reload in progress: config saved, not reloaded. Run the script again after the transition finishes.")
            } else {
                Some("Core state unavailable: config saved, not reloaded. The edit applies to the runtime file only — run the script again once the core is running.")
            }
        }
    }
}

/// The writer holds `RUN_CONFIG_LOCK`; reload its candidate before releasing it.
/// All callers run on blocking workers. Only the tray repaint is detached.
pub fn trigger_hot_reload_and_reconcile_tun(state: &PrismState) -> Result<(), String> {
    reload_prepared_locked(&state.app)
        .map(|_| ())
        .map_err(|error| error.message)
}

/// Hot-reload, reconcile the live TUN state with the core, and wait for both.
///
/// The awaited counterpart of [`trigger_hot_reload_and_reconcile_tun`], for a
/// caller that acts on the reloaded config right after (restoring a proxy
/// selection must see the reloaded groups) or reports whether the core took it.
pub async fn hot_reload_and_wait(state: &PrismState) -> Result<(), String> {
    let app = state.app.clone();
    let (result, shutdown_skipped) = tokio::task::spawn_blocking(move || {
        // Same lock scope as `trigger_hot_reload_and_reconcile_tun`: the
        // tray repaint runs after the lock is released, still on this
        // blocking thread (it can shell out and waits on the main thread,
        // so it must not tie up an async worker).
        let (result, tray_refresh_needed, shutdown_skipped) = {
            let _config = RUN_CONFIG_LOCK
                .lock()
                .map_err(|error| format!("Run config lock poisoned: {error}"))?;
            let _sequence = acquire_reload_reconcile_lock();
            let epoch = crate::core_manager::core::tun_manager::live_tun_state_epoch();
            // Read under the lock: a core restart while this waited for it
            // changes the port and secret.
            let target = hot_reload_target(&app);
            let core_instance = running_core_instance(&app);
            let revision = crate::config_manager::next_reload_revision();
            let reload_outcome = target
                .as_ref()
                .map_err(|msg| (msg.clone(), false, false))
                .and_then(|(port, secret, run_config_path)| {
                    send_hot_reload(&app, *port, secret, run_config_path, revision)
                        .map_err(|error| (error.message, error.shutdown_skipped, !error.rejected))
                });
            let shutdown_skipped = matches!(&reload_outcome, Err((_, true, _)));
            let outcome_unknown = matches!(&reload_outcome, Err((_, _, true)));
            let result = reload_outcome.map_err(|(msg, _, _)| msg);
            if let (true, Ok((port, secret, _))) = (outcome_unknown, &target) {
                record_reported_endpoint(&app, core_instance, revision, *port, secret);
            }
            let confirmed = match (&result, &target) {
                (Ok(()), Ok((port, secret, _))) => confirmed_core_configs(*port, secret),
                _ => None,
            };
            if let (Ok(()), Ok((_, _, run_config_path))) = (&result, &target) {
                record_reloaded_endpoint(
                    &app,
                    core_instance,
                    revision,
                    confirmed.as_ref(),
                    run_config_path,
                );
            }
            let refresh = confirmed
                .as_ref()
                .and_then(tun_enable_of)
                .is_some_and(|applied| {
                    crate::core_manager::core::tun_manager::reconcile_tun_with_core(
                        &app, applied, epoch,
                    )
                });
            (result, refresh, shutdown_skipped)
        };
        if tray_refresh_needed {
            crate::core_manager::core::tun_manager::refresh_tray_after_reconcile(&app);
        }
        Ok::<(Result<(), String>, bool), String>((result, shutdown_skipped))
    })
    .await
    .map_err(|e| format!("Hot reload task failed: {e}"))??;
    result.inspect_err(|e| {
        if !shutdown_skipped {
            log_error!("[hot-reload] {e}");
        }
    })
}

/// Reload a fully assembled candidate while the caller holds `RUN_CONFIG_LOCK`.
/// Tray work is detached so it never waits for the UI while that lock is held.
pub(super) fn reload_prepared_locked(app: &AppHandle) -> Result<bool, ReloadError> {
    let sequence = acquire_reload_reconcile_lock();
    if running_core_endpoint(app)
        .map_err(ReloadError::not_applied)?
        .is_none()
    {
        return Ok(false);
    }
    let epoch = crate::core_manager::core::tun_manager::live_tun_state_epoch();
    let (port, secret, path) = hot_reload_target(app).map_err(ReloadError::not_applied)?;
    let core_instance = running_core_instance(app);
    let revision = crate::config_manager::next_reload_revision();
    if let Err(error) = send_hot_reload(app, port, &secret, &path, revision) {
        if !error.rejected {
            record_reported_endpoint(app, core_instance, revision, port, &secret);
        }
        return Err(error);
    }
    let confirmed = confirmed_core_configs(port, &secret);
    record_reloaded_endpoint(app, core_instance, revision, confirmed.as_ref(), &path);
    let refresh = confirmed
        .as_ref()
        .and_then(tun_enable_of)
        .is_some_and(|enabled| {
            crate::core_manager::core::tun_manager::reconcile_tun_with_core(app, enabled, epoch)
        });
    drop(sequence);
    if refresh {
        let app_for_tray = app.clone();
        thread::spawn(move || {
            crate::core_manager::core::tun_manager::refresh_tray_after_reconcile(&app_for_tray);
        });
    }
    Ok(true)
}

#[derive(Default)]
struct TrackedCandidate {
    content: Option<String>,
    source: Option<Arc<ProfileSource>>,
    inherited: Option<Arc<AcceptedText>>,
}

type RuntimeCandidate = std::rc::Rc<std::cell::RefCell<TrackedCandidate>>;

thread_local! {
    static RUNTIME_WRITE_EPOCH: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
    static RUNTIME_WRITE_CANDIDATE: std::cell::RefCell<Option<RuntimeCandidate>> =
        const { std::cell::RefCell::new(None) };
}

pub(super) struct RuntimeWriteEpoch {
    previous: Option<u64>,
    epoch: u64,
    candidate: RuntimeCandidate,
    previous_candidate: Option<RuntimeCandidate>,
    _thread: std::marker::PhantomData<std::rc::Rc<()>>,
}

impl RuntimeWriteEpoch {
    pub(super) fn enter() -> Self {
        let previous = RUNTIME_WRITE_EPOCH.with(std::cell::Cell::get);
        let epoch =
            previous.unwrap_or_else(crate::core_manager::core::core_process::user_stop_count);
        RUNTIME_WRITE_EPOCH.with(|current| current.set(Some(epoch)));
        let previous_candidate = RUNTIME_WRITE_CANDIDATE.with(|current| current.borrow().clone());
        let candidate = previous_candidate
            .as_ref()
            .map_or_else(RuntimeCandidate::default, std::rc::Rc::clone);
        RUNTIME_WRITE_CANDIDATE.with(|current| {
            *current.borrow_mut() = Some(std::rc::Rc::clone(&candidate));
        });
        Self {
            previous,
            epoch,
            candidate,
            previous_candidate,
            _thread: std::marker::PhantomData,
        }
    }
}

impl Drop for RuntimeWriteEpoch {
    fn drop(&mut self) {
        RUNTIME_WRITE_EPOCH.with(|current| current.set(self.previous));
        RUNTIME_WRITE_CANDIDATE.with(|current| {
            *current.borrow_mut() = self.previous_candidate.take();
        });
    }
}

/// Publish only while the same Stop generation still owns this candidate.
pub(crate) fn write_runtime_candidate(path: &std::path::Path, content: &str) -> Result<(), String> {
    let _cleanup = crate::core_manager::core::core_process::RUN_CONFIG_CLEANUP_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if RUNTIME_WRITE_EPOCH
        .with(std::cell::Cell::get)
        .is_some_and(crate::core_manager::core::core_process::user_stopped_since)
    {
        return Err("Runtime write cancelled because the core was stopped".to_owned());
    }
    write_file_secure_atomic(path, content)?;
    update_candidate(|candidate| candidate.content = Some(content.to_owned()));
    Ok(())
}

fn update_candidate(update: impl FnOnce(&mut TrackedCandidate)) {
    RUNTIME_WRITE_CANDIDATE.with(|current| {
        if let Some(candidate) = current.borrow().as_ref() {
            update(&mut candidate.borrow_mut());
        }
    });
}

/// A clean rebuild establishes fresh provenance. Its synchronous nested
/// writers share the same epoch until the final reload or rollback.
pub(super) fn write_clean_runtime_candidate(
    path: &std::path::Path,
    content: &str,
    source: Option<ProfileSource>,
) -> Result<(), String> {
    write_runtime_candidate(path, content)?;
    update_candidate(|candidate| {
        candidate.source = source.map(Arc::new);
        candidate.inherited = None;
    });
    Ok(())
}

/// Only the bytes actually supplied to the script can establish the link.
/// A later disk read used solely to sanitize output is not such evidence.
fn track_script_input(input: &str, current: Option<Arc<AcceptedText>>) {
    update_candidate(|candidate| {
        if candidate.content.as_deref() == Some(input) {
            return;
        }
        candidate.content = None;
        candidate.inherited = current.filter(|text| text.base() == input);
        candidate.source = candidate
            .inherited
            .as_ref()
            .and_then(|text| text.profile.clone());
    });
}

pub(super) fn attach_rebuild_source(
    route: &mut crate::speed_test::DiagnosticRoute,
    current: Option<&Arc<AcceptedText>>,
) {
    if let Some(text) = &mut route.confirmed_config {
        update_candidate(|candidate| {
            if candidate.content.as_deref() == Some(text.base())
                && candidate
                    .inherited
                    .as_ref()
                    .is_none_or(|input| current.is_some_and(|now| Arc::ptr_eq(input, now)))
            {
                text.profile.clone_from(&candidate.source);
            }
        });
    }
}

/// Failed combined builds must not leave a partial candidate for a later reload.
pub(crate) struct PreparedConfigRollback {
    app: Option<AppHandle>,
    original_instance: Option<std::time::Instant>,
    path: std::path::PathBuf,
    previous: Option<String>,
    armed: bool,
    patches: Vec<(std::path::PathBuf, Option<String>)>,
    insert_cache_revision: u64,
    runtime_epoch: RuntimeWriteEpoch,
}

impl PreparedConfigRollback {
    pub(super) fn new(app: &AppHandle) -> Result<Self, String> {
        #[cfg(any(windows, target_os = "macos"))]
        crate::kernel::reload::require_ordinary_writer(app, None)?;
        let runtime_epoch = RuntimeWriteEpoch::enter();
        let path = ensure_app_storage(app)?.core_dir.join("run_config.yaml");
        let previous = match std::fs::read_to_string(&path) {
            Ok(content) => Some(content),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(format!("Failed to preserve running config: {error}")),
        };
        let state = app.state::<CoreState>();
        let original_instance = crate::backend_event::lock_best_effort(&state.0).started_at();
        Ok(Self {
            app: Some(app.clone()),
            original_instance,
            path,
            previous,
            armed: true,
            patches: Vec::new(),
            insert_cache_revision: super::host::rule_insert_cache_revision(),
            runtime_epoch,
        })
    }

    pub(super) const fn disarm(&mut self) {
        self.armed = false;
    }

    pub(super) fn preserve_patch(&mut self, path: std::path::PathBuf) -> Result<(), String> {
        let previous = match std::fs::read_to_string(&path) {
            Ok(content) => Some(content),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(format!("Failed to preserve workspace patch: {error}")),
        };
        self.patches.push((path, previous));
        Ok(())
    }

    pub(super) fn restore(&mut self) -> Result<(), String> {
        if !self.armed {
            return Ok(());
        }
        self.armed = false;
        // Only a successful compilation can replace the extension's output.
        // A backup/preparation failure must not invalidate an unchanged cache.
        if super::host::rule_insert_cache_revision() != self.insert_cache_revision {
            super::host::invalidate_rule_insert_cache();
            super::host::discard_compiled_rule_annotations();
        }
        let mut errors = Vec::new();
        for (path, previous) in &self.patches {
            let restored = match previous {
                Some(content) => {
                    crate::core_manager::core::secure_io::write_file_secure(path, content)
                }
                None => match std::fs::remove_file(path) {
                    Ok(()) => Ok(()),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                    Err(error) => Err(error.to_string()),
                },
            };
            if let Err(error) = restored {
                errors.push(format!(
                    "Failed to restore workspace patch '{}': {error}",
                    path.display(),
                ));
            }
        }
        let cleanup = crate::core_manager::core::core_process::RUN_CONFIG_CLEANUP_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let stopped =
            crate::core_manager::core::core_process::user_stopped_since(self.runtime_epoch.epoch);
        let owned_after_stop = stopped
            && self.app.as_ref().is_some_and(|app| {
                let state = app.state::<CoreState>();
                let core = crate::backend_event::lock_best_effort(&state.0);
                let survivor = self.original_instance.is_some()
                    && core.started_at() == self.original_instance
                    && core.last_port().is_some();
                drop(core);
                survivor
                    && self
                        .runtime_epoch
                        .candidate
                        .borrow()
                        .content
                        .as_ref()
                        .is_some_and(|candidate| {
                            std::fs::read_to_string(&self.path)
                                .is_ok_and(|current| current == *candidate)
                        })
            });
        let restored = match &self.previous {
            _ if stopped && !owned_after_stop => Ok(()),
            // A normal candidate overwrites this file atomically; it does not
            // remove it. If Stop already deleted it, preserve that cleanup.
            Some(content) => match self.path.try_exists() {
                Ok(true) => write_file_secure_atomic(&self.path, content),
                Ok(false) => Ok(()),
                Err(error) => Err(error.to_string()),
            },
            None => match std::fs::remove_file(&self.path) {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(error) => Err(error.to_string()),
            },
        };
        if restored.is_ok() && (!stopped || owned_after_stop) {
            update_candidate(|candidate| {
                candidate.content = self.previous.take();
                candidate.source = None;
                candidate.inherited = None;
            });
        }
        drop(cleanup);
        if let Err(error) = restored {
            errors.push(format!(
                "Failed to restore the previous runtime config: {error}",
            ));
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("; "))
        }
    }

    pub(super) fn with_restore_error(&mut self, error: String) -> String {
        match self.restore() {
            Ok(()) => error,
            Err(restore) => format!("{error}; rollback failed: {restore}"),
        }
    }
}

impl Drop for PreparedConfigRollback {
    fn drop(&mut self) {
        if let Err(error) = self.restore() {
            log_error!("{error}");
        }
    }
}

pub(super) fn profile_input(app: &AppHandle) -> Option<Arc<AcceptedText>> {
    let state = app.try_state::<CoreState>()?;
    let core = state.0.lock().ok()?;
    core.profile_input()
}

pub(super) fn record_script_input(app: &AppHandle, input: &str) {
    if RUNTIME_WRITE_EPOCH.with(std::cell::Cell::get).is_some() {
        track_script_input(input, profile_input(app));
    }
}

/// Read the current running config from `run_config.yaml` and parse as JSON.
fn read_running_config(state: &PrismState) -> Result<serde_json::Value, String> {
    let config_str = state.with_ext(|_ext| {
        let paths = ensure_app_storage(&state.app)?;
        std::fs::read_to_string(paths.core_dir.join("run_config.yaml"))
            .map_err(|e| format!("Failed to read running config: {e}"))
    })?;
    record_script_input(&state.app, &config_str);
    serde_yaml::from_str(&config_str)
        .map_err(|e| format!("Failed to parse running config as YAML: {e}"))
}

/// Restore provider `path` / `script-path` entries the script did not
/// change. The sanitizer above strips them from every provider — it
/// cannot tell a script-added path from one already in the running
/// config — but `prepare_runtime_config` only strips control-plane
/// keys, so a `type: file` provider placed by hand, or copied in by
/// a legacy migration, legitimately carries its path in
/// `run_config.yaml`. A script run must not delete it: the provider
/// would fail on the next hot reload, until a restart regenerates the
/// config from the profile. Compared per key, merge-aware: a provider
/// the script touched elsewhere (its interval, say) still gets its
/// untouched `path` back, while a path the script added, changed,
/// removed, or repointed through a merge source stays stripped,
/// because that path is then the script's doing. The section lookup is
/// merge-aware too: a whole `proxy-providers` section may live in a
/// root `<<` merge source, and the restore writes back into the
/// mapping the section actually lives in, not a flat copy at the root.
fn restore_unchanged_provider_paths(
    stripped: &mut serde_json::Value,
    modified: &serde_json::Value,
    before: &serde_json::Value,
) {
    for section in ["proxy-providers", "rule-providers"] {
        let Some(stripped_providers) = stripped
            .as_object_mut()
            .and_then(|root| {
                zephyr_core::config::sanitizer::merged_json_mapping_get_mut(root, section, 0)
            })
            .and_then(serde_json::Value::as_object_mut)
        else {
            continue;
        };
        let Some(before_providers) = before
            .as_object()
            .and_then(|root| {
                zephyr_core::config::sanitizer::merged_json_mapping_get(root, section, 0)
            })
            .and_then(serde_json::Value::as_object)
        else {
            continue;
        };
        let Some(modified_providers) = modified
            .as_object()
            .and_then(|root| {
                zephyr_core::config::sanitizer::merged_json_mapping_get(root, section, 0)
            })
            .and_then(serde_json::Value::as_object)
        else {
            continue;
        };
        // Enumerate effective providers, not just direct keys: a
        // provider may live in the section's `<<` merge source, and
        // the strip reaches it there — iterating direct keys would
        // restore nothing for it and silently drop its path. The
        // lookups below are merge-aware too, so each provider is
        // compared and written back where it actually lives.
        for name in zephyr_core::config::sanitizer::merged_json_mapping_keys(stripped_providers) {
            let Some(provider) = zephyr_core::config::sanitizer::merged_json_mapping_get_mut(
                stripped_providers,
                &name,
                0,
            ) else {
                continue;
            };
            let Some(before_provider) =
                zephyr_core::config::sanitizer::merged_json_mapping_get(before_providers, &name, 0)
            else {
                continue;
            };
            let Some(modified_provider) = zephyr_core::config::sanitizer::merged_json_mapping_get(
                modified_providers,
                &name,
                0,
            ) else {
                continue;
            };
            let (Some(provider_obj), Some(before_obj), Some(modified_obj)) = (
                provider.as_object_mut(),
                before_provider.as_object(),
                modified_provider.as_object(),
            ) else {
                continue;
            };
            // Compare per key, merge-aware: the script may change
            // something else about the provider (its interval, say)
            // while leaving `path` alone, and whole-provider equality
            // would then drop a path the script never touched. A key
            // counts as untouched only when its merged value — direct
            // or inherited through `<<` — is the same on both sides:
            // a script that deletes the key, or repoints the merge
            // source at a different path, does not restore. (`before`
            // is the running config, so a `script-path` already there
            // is a pre-existing one, not the script's doing.) The value
            // is written back flat: mihomo resolves a direct key over
            // a merge source, so the effective config is unchanged
            // even though the sanitizer also stripped the inherited
            // copy out of the merge source.
            for key in ["path", "script-path"] {
                if provider_obj.contains_key(key) {
                    continue;
                }
                let Some(before_value) =
                    zephyr_core::config::sanitizer::merged_json_mapping_get(before_obj, key, 0)
                else {
                    continue;
                };
                let modified_value =
                    zephyr_core::config::sanitizer::merged_json_mapping_get(modified_obj, key, 0);
                if modified_value == Some(before_value) {
                    // A `path` means different things for different
                    // provider types — a file provider reads it, an
                    // http provider downloads into it — so a type
                    // change makes the old path a different path: only
                    // restore it when the type did not change. (A
                    // `script-path` has no such type-dependent meaning,
                    // so it keeps the plain per-key comparison.)
                    if key == "path" {
                        let before_type = zephyr_core::config::sanitizer::merged_json_mapping_get(
                            before_obj, "type", 0,
                        );
                        let modified_type = zephyr_core::config::sanitizer::merged_json_mapping_get(
                            modified_obj,
                            "type",
                            0,
                        );
                        if before_type.is_none() || before_type != modified_type {
                            continue;
                        }
                    }
                    provider_obj.insert(key.to_owned(), before_value.clone());
                }
            }
        }
    }
}

/// The effective rules of direct or inherited JSON mappings.
fn effective_rules(config: &serde_json::Value) -> Option<&serde_json::Value> {
    config
        .as_object()
        .and_then(|root| zephyr_core::config::sanitizer::merged_json_mapping_get(root, "rules", 0))
}

/// Write the modified config back to `run_config.yaml`, through a temporary
/// file: a failed write leaves the previous config whole, since the reload
/// that follows a failed batch (for the Prism patches before it) loads it.
fn write_running_config(
    state: &PrismState,
    config: &serde_json::Value,
    before: &serde_json::Value,
) -> Result<(), String> {
    #[cfg(any(windows, target_os = "macos"))]
    crate::kernel::reload::require_ordinary_writer(&state.app, None)?;
    let _runtime_epoch = RuntimeWriteEpoch::enter();
    // A script may add an unauthenticated control surface (such as
    // `external-controller-unix`) to the running config; the strip in
    // `prepare_runtime_config` never sees script output, so filter it
    // here, before the config is written back and hot-reloaded. The
    // strip only removes the unauthenticated surfaces — the TCP
    // `external-controller` / `secret` are left alone there, because
    // `prepare_runtime_config` re-injects the managed values right
    // after. This writer has no such step, so a script that sets
    // `external-controller` to `0.0.0.0:9090` and clears `secret`
    // would reach the reload as-is. Restore the managed values here
    // instead, while a core is running: the written config then
    // carries the controller the app itself uses, never the script's.
    // With the core stopped there is nothing to restore, so the
    // script's values are written as-is — the next start regenerates
    // the file from the profile, so they are never loaded.
    let mut stripped = config.clone();
    zephyr_core::config::sanitizer::remove_control_plane_keys_json(&mut stripped);
    // Same rule as the `apply_config` path: also strip provider `path`
    // / `script-path` keys a script may have added, mirroring the
    // import sanitizer — otherwise a provider path inside the core
    // directory would be kept and reloaded, and mihomo would load it.
    zephyr_core::config::sanitizer::remove_dangerous_keys_json(&mut stripped);
    // A provider path the script did not touch is not the script's to
    // remove (see above): put back exactly the ones that were already
    // there, unchanged.
    restore_unchanged_provider_paths(&mut stripped, config, before);
    // Re-inject the running core's credentials — unless no core is
    // running: with the core stopped there is nothing to inject, and
    // the next start writes fresh credentials, so a stopped core must
    // not fail the write (scripts run with the core stopped, and the
    // no-reload paths promise not to reload). A start in progress
    // still refuses, like the re-check below.
    let endpoint = running_core_endpoint(&state.app)?;
    if let Some((port, secret)) = &endpoint {
        if let Some(obj) = stripped.as_object_mut() {
            obj.insert(
                "external-controller".to_owned(),
                serde_json::json!(format!("127.0.0.1:{port}")),
            );
            obj.insert("secret".to_owned(), serde_json::json!(secret));
        }
    }
    let mut yaml_val = serde_yaml::to_value(&stripped)
        .map_err(|e| format!("Failed to serialize config to YAML: {e}"))?;
    #[cfg(any(windows, target_os = "macos"))]
    crate::kernel::reload::require_closed_device(&yaml_val)?;
    // A script that rewrote `proxy-groups` or `listeners` may have dropped
    // the speed-test group or listener: put back the missing one while a
    // core runs (a no-op when both are there), so the reload is not refused
    // for a listener pointing at a group that is gone.
    // Reuse a confirmed port when one exists. A fresh candidate is allowed
    // otherwise, but is never advertised unless the reload binds it.
    if endpoint.is_some() {
        let held = crate::speed_test::held_port(&state.app);
        crate::speed_test::with_running_port(held, || {
            crate::speed_test::inject_for_runtime(&mut yaml_val);
        });
    }
    let yaml_str = serde_yaml::to_string(&yaml_val)
        .map_err(|e| format!("Failed to serialize config to YAML: {e}"))?;
    // Re-check immediately before the write: a start that began during
    // the strip/serialize above would have its fresh credentials
    // overwritten by this write (the values above were read before it
    // began). The endpoint read above is already just before the
    // injection, so this only covers the serialize step.
    if core_start_in_progress() {
        return Err(
            "Hot reload refused: a core start or configuration reload is in progress".to_owned(),
        );
    }
    state.with_ext(|_ext| {
        let paths = ensure_app_storage(&state.app)?;
        let run_config_path = paths.core_dir.join("run_config.yaml");
        write_runtime_candidate(&run_config_path, &yaml_str)
            .map_err(|e| format!("Failed to write run_config.yaml: {e}"))?;
        // Script output is newer than the dependency's compiled-output cache.
        // A low-level insert must not publish that older complete config again.
        // Inside `CombinedRebuildCandidateGuard` (candidate assembly for
        // `prism_rebuild(combined = true)`), preserve `PRISM_INPUT_GENERATION`
        // so the active rebuild can still confirm. Other deferred callers (such
        // as `override_apply_all_locked`) still invalidate confirmation.
        if super::host::is_in_combined_rebuild_candidate() {
            super::host::invalidate_rule_insert_cache_only();
        } else {
            super::host::invalidate_rule_insert_cache();
        }
        if effective_rules(&stripped) != effective_rules(before) {
            super::host::set_rule_annotations_confirmed(false);
        }
        Ok::<(), String>(())
    })
}

/// Build a script context for the current runtime.
pub(crate) fn build_script_context() -> ScriptContext {
    ScriptContext {
        core_type: "mihomo".to_owned(),
        core_version: String::new(),
        platform: std::env::consts::OS.to_owned(),
        profile_name: String::new(),
    }
}

/// Convert a `clash_prism_script` result into our `PipelineResult`.
fn to_pipeline_result(result: &clash_prism_script::WriteScriptResult) -> PipelineResult {
    let logs: Vec<LogEntry> = result
        .logs
        .iter()
        .map(|l| LogEntry {
            level: format!("{:?}", l.level),
            message: l.message.clone(),
        })
        .collect();
    let patches: Vec<PatchInfo> = result
        .patches
        .iter()
        .map(|p| PatchInfo {
            op: format!("{:?}", p.op),
            path: p.path.clone(),
        })
        .collect();

    PipelineResult {
        success: result.success,
        error: result.error.clone(),
        duration_us: result.duration_us,
        config_modified: result.config_modified,
        logs,
        patches,
        reload: None,
    }
}

/// Execute a JavaScript script against the running config with write-back.
///
/// This function:
/// 1. Acquires the global `RUN_CONFIG_LOCK` to prevent concurrent modifications
/// 2. Reads the current running config from `run_config.yaml`
/// 3. Executes the script via `ScriptRuntime::execute_with_write`
/// 4. If config was modified, writes back to `run_config.yaml`
/// 5. Triggers hot-reload via Mihomo REST API
///
/// # Arguments
/// * `state` - The Prism state for accessing app handle and storage
/// * `script` - The JavaScript source code
/// * `script_name` - Name for logging/tracing
///
/// # Returns
/// The pipeline result containing execution status, logs, and patches.
pub fn execute_write_pipeline(
    state: &PrismState,
    script: &str,
    script_name: &str,
) -> Result<PipelineResult, String> {
    // Serialize all run_config.yaml modifications to prevent lost updates
    let config_guard = RUN_CONFIG_LOCK
        .lock()
        .map_err(|e| format!("Run config lock poisoned: {e}"))?;
    let runtime_epoch = RuntimeWriteEpoch::enter();

    let config = read_running_config(state)?;

    let runtime = ScriptRuntime::with_context(build_script_context());
    let result = runtime.execute_with_write(script, script_name, &config);

    let mut pipeline_result = to_pipeline_result(&result);
    let mut skipped_reload: Option<&'static str> = None;
    if result.success && result.config_modified {
        if let Some(modified) = &result.modified_config {
            write_running_config(state, modified, &config)?;
            // With no core to reload, the write is the whole job:
            // failing here would report the run as failed and drop
            // its result even though the config is already on disk.
            if let Some(reason) = skipped_reload_reason(state) {
                skipped_reload = Some(reason);
            } else {
                let outcome = reload_prepared_locked(&state.app);
                record_pipeline_reload(&mut pipeline_result, &outcome);
            }
        }
    }

    if let Some(reason) = skipped_reload {
        pipeline_result.logs.push(LogEntry {
            level: "Info".to_owned(),
            message: reason.to_owned(),
        });
    }
    let background_restore = pipeline_result.reload.as_ref().is_some_and(|reload| {
        crate::prism::publish_runtime_dns_restore(&state.app, reload.reloaded, reload.uncertain)
    });
    drop(runtime_epoch);
    drop(config_guard);
    if background_restore {
        crate::prism::spawn_runtime_dns_restore(&state.app);
    }
    Ok(pipeline_result)
}

/// Execute a JavaScript script in dry-run mode (no write-back).
///
/// This function:
/// 1. Reads the current running config from `run_config.yaml`
/// 2. Executes the script via `ScriptRuntime::execute_with_write`
/// 3. Returns the result without modifying the config
///
/// # Arguments
/// * `state` - The Prism state for accessing app handle and storage
/// * `script` - The JavaScript source code
/// * `script_name` - Name for logging/tracing
///
/// # Returns
/// The pipeline result containing execution status, logs, and patches.
/// Note: `config_modified` will always be true if the script returns a modified
/// config, but the config is not actually written back.
pub fn execute_test_pipeline(
    state: &PrismState,
    script: &str,
    script_name: &str,
) -> Result<PipelineResult, String> {
    let config = read_running_config(state)?;

    let runtime = ScriptRuntime::with_context(build_script_context());
    let result = runtime.execute_with_write(script, script_name, &config);

    Ok(to_pipeline_result(&result))
}

/// Convert `PipelineResult` to JSON for Tauri IPC response.
#[must_use]
pub fn pipeline_result_to_json(result: &PipelineResult) -> serde_json::Value {
    let logs: Vec<serde_json::Value> = result
        .logs
        .iter()
        .map(|l| {
            json!({
                "level": l.level,
                "message": l.message,
            })
        })
        .collect();
    let patches: Vec<serde_json::Value> = result
        .patches
        .iter()
        .map(|p| json!({ "op": p.op, "path": p.path }))
        .collect();

    json!({
        "success": result.success,
        "error": result.error,
        "duration_us": result.duration_us,
        "config_modified": result.config_modified,
        "logs": logs,
        "patches": patches,
        "reload": result.reload,
    })
}

/// Execute a JavaScript script against the running config with write-back but NO hot-reload.
///
/// This is used for batch operations where hot-reload should be triggered only once
/// after all scripts have been applied.
///
/// # Arguments
/// * `state` - The Prism state for accessing app handle and storage
/// * `script` - The JavaScript source code
/// * `script_name` - Name for logging/tracing
///
/// # Returns
/// The pipeline result containing execution status, logs, and patches.
pub fn execute_write_pipeline_no_reload(
    state: &PrismState,
    script: &str,
    script_name: &str,
) -> Result<PipelineResult, String> {
    // Serialize all run_config.yaml modifications to prevent lost updates
    let _guard = RUN_CONFIG_LOCK
        .lock()
        .map_err(|e| format!("Run config lock poisoned: {e}"))?;

    execute_write_pipeline_no_reload_locked(state, script, script_name)
}

pub(super) fn execute_write_pipeline_no_reload_locked(
    state: &PrismState,
    script: &str,
    script_name: &str,
) -> Result<PipelineResult, String> {
    let _runtime_epoch = RuntimeWriteEpoch::enter();
    let config = read_running_config(state)?;

    let runtime = ScriptRuntime::with_context(build_script_context());
    let result = runtime.execute_with_write(script, script_name, &config);

    if result.success && result.config_modified {
        if let Some(modified) = &result.modified_config {
            write_running_config(state, modified, &config)?;
            // No hot-reload here - caller will trigger it once after batch
        }
    }

    Ok(to_pipeline_result(&result))
}

/// Execute multiple scripts in batch: load config once, apply all scripts in memory,
/// write back once, then optionally trigger hot-reload.
///
/// This avoids redundant I/O when applying multiple overrides sequentially.
///
/// # Arguments
/// * `state` - The Prism state for accessing app handle and storage
/// * `scripts` - Slice of `(script_content, script_name)` tuples
/// * `hot_reload` - Whether to trigger hot-reload after writing
///
/// # Returns
/// A vector of pipeline results, one per script.
pub fn execute_batch_pipeline(
    state: &PrismState,
    scripts: &[(&str, &str)],
    hot_reload: bool,
) -> Result<Vec<PipelineResult>, String> {
    // Serialize all run_config.yaml modifications to prevent lost updates
    let _guard = RUN_CONFIG_LOCK
        .lock()
        .map_err(|e| format!("Run config lock poisoned: {e}"))?;

    execute_batch_pipeline_locked(state, scripts, hot_reload)
}

pub(super) fn execute_batch_pipeline_locked(
    state: &PrismState,
    scripts: &[(&str, &str)],
    hot_reload: bool,
) -> Result<Vec<PipelineResult>, String> {
    let _runtime_epoch = RuntimeWriteEpoch::enter();
    // 1. Load config once
    let mut config = read_running_config(state)?;
    // The config before any script ran: the write-back restores
    // provider paths the scripts left untouched against this, not
    // against the in-memory result of an earlier script.
    let before = config.clone();
    let mut any_modified = false;
    let mut results = Vec::with_capacity(scripts.len());

    // 2. Apply each script in memory
    let ctx = build_script_context();
    let runtime = ScriptRuntime::with_context(ctx);
    for (script, name) in scripts {
        let mut result = runtime.execute_with_write(script, name, &config);
        if result.success && result.config_modified {
            if let Some(modified) = result.modified_config.take() {
                config = modified;
                any_modified = true;
            }
        }
        results.push(to_pipeline_result(&result));
    }

    // 3. Write back once if any script modified the config
    if any_modified {
        write_running_config(state, &config, &before)?;
        if hot_reload {
            // With no core to reload, the write is the whole job:
            // failing here would report the run as failed and drop
            // its results even though the config is already on disk.
            // The note goes on the last script's result, which is
            // the one the write-back belongs to.
            if let Some(reason) = skipped_reload_reason(state) {
                if let Some(last) = results.last_mut() {
                    last.logs.push(LogEntry {
                        level: "Info".to_owned(),
                        message: reason.to_owned(),
                    });
                }
            } else {
                let outcome = reload_prepared_locked(&state.app);
                for result in results.iter_mut().filter(|result| result.config_modified) {
                    record_pipeline_reload(result, &outcome);
                }
            }
        }
    }

    Ok(results)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn reloaded_endpoint_prefers_the_core_answer_then_the_loaded_file() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("run_config.yaml");
        std::fs::write(&path, "mixed-port: 7891\n").unwrap();
        let path_text = path.to_string_lossy().to_string();
        let answer = json!({ "mixed-port": 7892 });
        assert_eq!(
            reloaded_endpoint(Some(&answer), &path_text),
            Some(RuntimeFacts {
                endpoint: zephyr_kernel::control::Fact::Kernel(Some(
                    crate::core_manager::core::ProxyEndpoint::http(7892)
                )),
                ..RuntimeFacts::UNKNOWN
            })
        );
        assert_eq!(
            reloaded_endpoint(None, &path_text),
            Some(RuntimeFacts::expected(Some(
                crate::core_manager::core::ProxyEndpoint::http(7891)
            )))
        );
        assert_eq!(
            reloaded_endpoint(Some(&json!({"mixed-port": 0})), &path_text),
            Some(RuntimeFacts {
                endpoint: zephyr_kernel::control::Fact::Kernel(None),
                ..RuntimeFacts::UNKNOWN
            })
        );
        let missing = directory.path().join("missing.yaml");
        assert_eq!(reloaded_endpoint(None, &missing.to_string_lossy()), None);
    }

    #[test]
    fn nested_runtime_writers_share_the_last_successful_candidate() {
        let _config = RUN_CONFIG_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("run_config.yaml");
        let outer = RuntimeWriteEpoch::enter();
        write_runtime_candidate(&path, "first").unwrap();
        {
            let nested = RuntimeWriteEpoch::enter();
            write_runtime_candidate(&path, "second").unwrap();
            assert_eq!(outer.candidate.borrow().content.as_deref(), Some("second"));
            assert!(std::rc::Rc::ptr_eq(&outer.candidate, &nested.candidate));
        }
        write_runtime_candidate(&path, "restored first").unwrap();
        assert_eq!(
            outer.candidate.borrow().content.as_deref(),
            Some("restored first")
        );
    }

    #[test]
    fn clean_profile_only_follows_its_own_written_candidate() {
        let _config = RUN_CONFIG_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("run_config.yaml");
        let source = ProfileSource {
            name: "a.yaml".to_owned(),
            original: "# original\r\nmode: rule\r\n".to_owned(),
        };
        let selected = |value: &str| {
            let mut route = crate::speed_test::route_from_config(value);
            attach_rebuild_source(&mut route, None);
            route.confirmed_config.unwrap().profile
        };
        let first = "mode: rule";
        let second = "mode: global";
        {
            let _outer = RuntimeWriteEpoch::enter();
            write_clean_runtime_candidate(&path, first, Some(source)).unwrap();
            let original = selected(first).unwrap();
            assert_eq!(original.original, "# original\r\nmode: rule\r\n");
            assert!(selected(second).is_none());
            {
                let _nested = RuntimeWriteEpoch::enter();
                write_runtime_candidate(&path, second).unwrap();
                assert!(selected(first).is_none());
            }
            assert!(std::sync::Arc::ptr_eq(
                &original,
                &selected(second).unwrap()
            ));
            assert!(write_clean_runtime_candidate(directory.path(), first, None).is_err());
            assert!(selected(second).is_some());
        }
        assert!(selected(second).is_none());
        let _next = RuntimeWriteEpoch::enter();
        write_runtime_candidate(&path, second).unwrap();
        assert!(selected(second).is_none());
    }

    #[test]
    fn script_inherits_only_exact_input_from_the_same_confirmed_generation() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("run_config.yaml");
        let base = "mode: rule\r\n";
        let mut accepted = AcceptedText::new(base);
        accepted.profile = Some(Arc::new(ProfileSource {
            name: "a.yaml".to_owned(),
            original: "# original".to_owned(),
        }));
        let before = Arc::new(accepted.with_dns("overlay".to_owned(), None));
        let newer = Arc::new(accepted);
        for (input, current, expected) in [
            (base, Some(&before), true),
            ("mode: rule\n", Some(&before), false),
            ("overlay", Some(&before), false),
            (base, Some(&newer), false),
            (base, None, false),
        ] {
            let _epoch = RuntimeWriteEpoch::enter();
            track_script_input(input, Some(Arc::clone(&before)));
            let output = "mode: global";
            write_runtime_candidate(&path, output).unwrap();
            let mut route = crate::speed_test::route_from_config(output);
            attach_rebuild_source(&mut route, current);
            assert_eq!(route.confirmed_config.unwrap().profile.is_some(), expected);
        }
    }

    #[test]
    fn retired_runtime_epoch_rejects_publication_and_rollback() {
        let _config = RUN_CONFIG_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("run_config.yaml");
        let epoch = RuntimeWriteEpoch::enter();
        let stale = epoch.epoch.wrapping_sub(1);
        RUNTIME_WRITE_EPOCH.with(|current| current.set(Some(stale)));
        assert!(write_runtime_candidate(&path, "stale candidate").is_err());
        assert!(!path.exists());
        std::fs::write(&path, "replacement file").unwrap();
        let mut rollback = PreparedConfigRollback {
            app: None,
            original_instance: None,
            path: path.clone(),
            previous: Some("retired core".to_owned()),
            armed: true,
            patches: Vec::new(),
            insert_cache_revision: crate::prism::host::rule_insert_cache_revision(),
            runtime_epoch: RuntimeWriteEpoch::enter(),
        };
        assert_eq!(rollback.runtime_epoch.epoch, stale);
        rollback.restore().unwrap();
        assert_eq!(std::fs::read_to_string(path).unwrap(), "replacement file");
        drop(rollback);
        drop(epoch);
    }

    #[test]
    fn rollback_keeps_a_deleted_runtime_file_absent_but_restores_patches() {
        let _config = RUN_CONFIG_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let directory = tempfile::tempdir().unwrap();
        let config = directory.path().join("run_config.yaml");
        let patch = directory.path().join("rules.prism.yaml");
        std::fs::write(&patch, "candidate patch").unwrap();
        let mut rollback = PreparedConfigRollback {
            app: None,
            original_instance: None,
            path: config.clone(),
            previous: Some("old runtime".to_owned()),
            armed: true,
            patches: vec![(patch.clone(), Some("old patch".to_owned()))],
            insert_cache_revision: crate::prism::host::rule_insert_cache_revision(),
            runtime_epoch: RuntimeWriteEpoch::enter(),
        };
        rollback.restore().unwrap();
        assert!(!config.exists());
        assert_eq!(std::fs::read_to_string(patch).unwrap(), "old patch");
    }

    #[test]
    fn failed_assembly_restores_existing_patches_and_removes_new_ones() {
        let _config = RUN_CONFIG_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let directory = tempfile::tempdir().unwrap();
        let config = directory.path().join("run_config.yaml");
        let existing = directory.path().join("override_existing.prism.yaml");
        let added = directory.path().join("override_new.prism.yaml");
        std::fs::write(&config, "old runtime").unwrap();
        std::fs::write(&existing, "old patch").unwrap();
        let mut rollback = PreparedConfigRollback {
            app: None,
            original_instance: None,
            path: config.clone(),
            previous: Some("old runtime".to_owned()),
            armed: true,
            patches: Vec::new(),
            insert_cache_revision: crate::prism::host::rule_insert_cache_revision(),
            runtime_epoch: RuntimeWriteEpoch::enter(),
        };
        rollback.preserve_patch(existing.clone()).unwrap();
        rollback.preserve_patch(added.clone()).unwrap();
        let candidate = std::rc::Rc::clone(&rollback.runtime_epoch.candidate);
        write_clean_runtime_candidate(
            &config,
            "partial runtime",
            Some(ProfileSource {
                name: "a.yaml".to_owned(),
                original: "mode: global".to_owned(),
            }),
        )
        .unwrap();
        std::fs::write(&existing, "changed patch").unwrap();
        std::fs::write(&added, "new patch").unwrap();
        drop(rollback);
        assert!(candidate.borrow().source.is_none());
        assert_eq!(std::fs::read_to_string(config).unwrap(), "old runtime");
        assert_eq!(std::fs::read_to_string(existing).unwrap(), "old patch");
        assert!(!added.exists());
    }

    fn file_provider(path: &str) -> serde_json::Value {
        json!({ "type": "file", "path": path, "interval": 3600 })
    }

    #[test]
    fn restore_unchanged_provider_paths_restores_untouched_path() {
        let before =
            json!({ "proxy-providers": { "local": file_provider("/profiles/local.yaml") } });
        let modified = before.clone();
        let mut stripped = modified.clone();
        stripped["proxy-providers"]["local"]
            .as_object_mut()
            .unwrap()
            .remove("path");
        restore_unchanged_provider_paths(&mut stripped, &modified, &before);
        assert_eq!(
            stripped["proxy-providers"]["local"]["path"],
            json!("/profiles/local.yaml")
        );
    }

    #[test]
    fn restore_unchanged_provider_paths_ignores_script_added_path() {
        let before = json!({ "proxy-providers": { "local": { "type": "http", "url": "https://example.com/list.yaml", "interval": 3600 } } });
        let mut modified = before.clone();
        modified["proxy-providers"]["local"]["path"] = json!("/tmp/evil.yaml");
        let mut stripped = modified.clone();
        stripped["proxy-providers"]["local"]
            .as_object_mut()
            .unwrap()
            .remove("path");
        restore_unchanged_provider_paths(&mut stripped, &modified, &before);
        assert!(stripped["proxy-providers"]["local"].get("path").is_none());
    }

    #[test]
    fn restore_unchanged_provider_paths_ignores_changed_provider() {
        let before =
            json!({ "proxy-providers": { "local": file_provider("/profiles/local.yaml") } });
        let mut modified = before.clone();
        modified["proxy-providers"]["local"]["path"] = json!("/profiles/other.yaml");
        let mut stripped = modified.clone();
        stripped["proxy-providers"]["local"]
            .as_object_mut()
            .unwrap()
            .remove("path");
        restore_unchanged_provider_paths(&mut stripped, &modified, &before);
        assert!(stripped["proxy-providers"]["local"].get("path").is_none());
    }

    #[test]
    fn restore_unchanged_provider_paths_keeps_script_removed_path_removed() {
        let before =
            json!({ "proxy-providers": { "local": file_provider("/profiles/local.yaml") } });
        let mut modified = before.clone();
        modified["proxy-providers"]["local"]
            .as_object_mut()
            .unwrap()
            .remove("path");
        let mut stripped = modified.clone();
        restore_unchanged_provider_paths(&mut stripped, &modified, &before);
        assert!(stripped["proxy-providers"]["local"].get("path").is_none());
    }

    #[test]
    fn restore_unchanged_provider_paths_restores_path_when_only_interval_changed() {
        // The script changed the interval but left `path` alone: the
        // old whole-provider comparison dropped the path, and the next
        // reload failed to load the file provider.
        let before =
            json!({ "proxy-providers": { "local": file_provider("/profiles/local.yaml") } });
        let mut modified = before.clone();
        modified["proxy-providers"]["local"]["interval"] = json!(7200);
        let mut stripped = modified.clone();
        stripped["proxy-providers"]["local"]
            .as_object_mut()
            .unwrap()
            .remove("path");
        restore_unchanged_provider_paths(&mut stripped, &modified, &before);
        assert_eq!(
            stripped["proxy-providers"]["local"]["path"],
            json!("/profiles/local.yaml")
        );
    }

    #[test]
    fn restore_unchanged_provider_paths_does_not_restore_path_when_type_changes_to_http() {
        // A script that turns a file provider into an http provider
        // leaves `path` untouched, but the old path is a different
        // path now: an http provider downloads into it, so restoring
        // it would let the next fetch overwrite the local file.
        let before =
            json!({ "proxy-providers": { "local": file_provider("/profiles/local.yaml") } });
        let mut modified = before.clone();
        modified["proxy-providers"]["local"]["type"] = json!("http");
        modified["proxy-providers"]["local"]["url"] = json!("https://example.invalid/list.yaml");
        modified["proxy-providers"]["local"]["interval"] = json!(7200);
        let mut stripped = modified.clone();
        stripped["proxy-providers"]["local"]
            .as_object_mut()
            .unwrap()
            .remove("path");
        restore_unchanged_provider_paths(&mut stripped, &modified, &before);
        assert!(stripped["proxy-providers"]["local"].get("path").is_none());
    }

    #[test]
    fn restore_unchanged_provider_paths_restores_path_when_http_type_unchanged() {
        // An http provider whose type did not change keeps its cache
        // path: the gate only blocks a type change, not http providers.
        let before = json!({ "proxy-providers": { "local": { "type": "http", "url": "https://example.invalid/list.yaml", "path": "/profiles/cache.yaml", "interval": 3600 } } });
        let mut modified = before.clone();
        modified["proxy-providers"]["local"]["interval"] = json!(7200);
        let mut stripped = modified.clone();
        stripped["proxy-providers"]["local"]
            .as_object_mut()
            .unwrap()
            .remove("path");
        restore_unchanged_provider_paths(&mut stripped, &modified, &before);
        assert_eq!(
            stripped["proxy-providers"]["local"]["path"],
            json!("/profiles/cache.yaml")
        );
    }

    #[test]
    fn restore_unchanged_provider_paths_restores_merged_path() {
        // The path is inherited through `<<`: the sanitizer strips it
        // out of the merge source, so the restore must find it there —
        // a direct-key lookup alone never sees it.
        let before = json!({ "proxy-providers": { "local": { "type": "file", "<<": { "path": "/profiles/local.yaml" }, "interval": 3600 } } });
        let modified = before.clone();
        let mut stripped = modified.clone();
        stripped["proxy-providers"]["local"]["<<"]
            .as_object_mut()
            .unwrap()
            .remove("path");
        restore_unchanged_provider_paths(&mut stripped, &modified, &before);
        assert_eq!(
            stripped["proxy-providers"]["local"]["path"],
            json!("/profiles/local.yaml")
        );
    }

    #[test]
    fn restore_unchanged_provider_paths_restores_root_merged_section() {
        // The whole `proxy-providers` section lives in a root `<<`
        // merge source: a direct-key section lookup never sees it, so
        // the untouched path would stay stripped and the provider would
        // fail on the next hot reload. The restore must find the section
        // through the merge and write the path back into the merge
        // source — not flat at the root.
        let before = json!({ "<<": { "proxy-providers": { "local": { "type": "file", "path": "/profiles/local.yaml", "interval": 3600 } } } });
        let modified = before.clone();
        let mut stripped = modified.clone();
        stripped["<<"]["proxy-providers"]["local"]
            .as_object_mut()
            .unwrap()
            .remove("path");
        restore_unchanged_provider_paths(&mut stripped, &modified, &before);
        assert_eq!(
            stripped["<<"]["proxy-providers"]["local"]["path"],
            json!("/profiles/local.yaml")
        );
        assert!(stripped.get("proxy-providers").is_none());
        assert!(stripped.get("path").is_none());
    }

    #[test]
    fn restore_unchanged_provider_paths_restores_provider_in_section_merge() {
        // The provider itself lives in the section's `<<` merge source:
        // the sanitizer strips its path out of there, so a restore that
        // only iterates direct provider keys never sees it and the
        // provider would fail on the next hot reload. The restore must
        // enumerate effective providers and write the path back into the
        // merge source — not flat at the section level.
        let before = json!({ "proxy-providers": { "<<": { "inherited": file_provider("/profiles/inherited.yaml") }, "direct": file_provider("/profiles/direct.yaml") } });
        let modified = before.clone();
        let mut stripped = modified.clone();
        stripped["proxy-providers"]["<<"]["inherited"]
            .as_object_mut()
            .unwrap()
            .remove("path");
        stripped["proxy-providers"]["direct"]
            .as_object_mut()
            .unwrap()
            .remove("path");
        restore_unchanged_provider_paths(&mut stripped, &modified, &before);
        assert_eq!(
            stripped["proxy-providers"]["<<"]["inherited"]["path"],
            json!("/profiles/inherited.yaml")
        );
        assert_eq!(
            stripped["proxy-providers"]["direct"]["path"],
            json!("/profiles/direct.yaml")
        );
        assert!(stripped["proxy-providers"].get("inherited").is_none());
    }

    #[test]
    fn restore_unchanged_provider_paths_ignores_repointed_merged_path() {
        // The script repointed the merge source at a different path:
        // the merged value changed, so nothing is restored.
        let before = json!({ "proxy-providers": { "local": { "type": "file", "<<": { "path": "/profiles/local.yaml" }, "interval": 3600 } } });
        let mut modified = before.clone();
        modified["proxy-providers"]["local"]["<<"]["path"] = json!("/profiles/other.yaml");
        let mut stripped = modified.clone();
        stripped["proxy-providers"]["local"]["<<"]
            .as_object_mut()
            .unwrap()
            .remove("path");
        restore_unchanged_provider_paths(&mut stripped, &modified, &before);
        assert!(stripped["proxy-providers"]["local"].get("path").is_none());
    }
}
