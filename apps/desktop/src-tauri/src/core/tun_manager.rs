#[cfg(target_os = "macos")]
use crate::kernel::supervisor::macos_root;
#[cfg(any(test, target_os = "macos"))]
use crate::kernel::supervisor::{receipt, OwnedPid};
use std::sync::atomic::Ordering;
use std::time::Duration;
use tauri::{AppHandle, Manager as _};

#[cfg(not(target_os = "macos"))]
use super::core_process::resolve_app_paths;
#[cfg(target_os = "macos")]
use super::core_process::{
    ensure_executable, generate_secret, get_core_exe_path, resolve_app_paths,
};
use super::secure_io::write_file_secure;
use super::{TUN_MODE_ACTIVE, TUN_TOGGLING};

/// Executable path of the root core this process started, if any.
///
/// Used as a fallback when the managed binary can no longer be resolved (for
/// example it was replaced or removed while the app kept running), so the exit
/// path can still terminate the app's own root core.
static ROOT_CORE_EXE: std::sync::Mutex<Option<std::path::PathBuf>> = std::sync::Mutex::new(None);

/// Record the executable of the root core started by this process.
pub fn record_root_core_exe(path: &std::path::Path) {
    if let Ok(mut guard) = ROOT_CORE_EXE.lock() {
        *guard = Some(path.to_path_buf());
    }
}

/// Executable of the root core started by this process, when known.
#[must_use]
pub fn last_root_core_exe() -> Option<std::path::PathBuf> {
    ROOT_CORE_EXE.lock().ok().and_then(|guard| guard.clone())
}

/// Set TUN mode active state
pub fn set_tun_mode(active: bool) {
    TUN_MODE_ACTIVE.store(active, Ordering::SeqCst);
}

/// Check if TUN mode is currently active
pub fn is_tun_mode() -> bool {
    TUN_MODE_ACTIVE.load(Ordering::SeqCst)
}

/// Try to acquire TUN toggle lock. Returns true if acquired, false if already toggling.
pub fn try_acquire_tun_toggle() -> bool {
    TUN_TOGGLING
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_ok()
}

/// Release TUN toggle lock
#[tauri::command]
pub fn release_tun_toggle() {
    TUN_TOGGLING.store(false, Ordering::SeqCst);
}

/// Check if TUN toggle is in progress
pub fn is_tun_toggling() -> bool {
    TUN_TOGGLING.load(Ordering::SeqCst)
}

fn tun_config_lock_error(error: &str) -> String {
    let marker = if error.starts_with(crate::config_manager::RUN_CONFIG_POISONED) {
        "TUN_UPDATE_POISONED"
    } else {
        "TUN_UPDATE_BUSY"
    };
    format!("{marker}: {error}")
}

const TUN_RETIRED: &str = "TUN_RECORD_RETIRED: the observed core is no longer current";
const TUN_UNKNOWN: &str = "TUN_UPDATE_UNCONFIRMED: controller did not confirm the change";
const TUN_REFUSED: &str = "Core rejected TUN mode change";

// Windows owns both directions through a checked host handoff. Neither a
// matching RunRef nor a stopped retry authorizes an independent device write.
fn require_inline_tun() -> Result<(), String> {
    if cfg!(any(windows, target_os = "macos")) {
        return Err(TUN_RETIRED.to_owned());
    }
    Ok(())
}

fn read_runtime_tun(writer: &crate::kernel::control::Writer<'_>) -> Option<bool> {
    let (status, bytes) = writer
        .send(
            &zephyr_kernel::ClashRequest::get_configs(),
            Duration::from_secs(5),
        )
        .ok()?;
    if !status.is_success() {
        return None;
    }
    reported_tun_value(&bytes)
}

fn reset_preference(app: &AppHandle) -> Result<(), String> {
    crate::commit_settings(app, |settings| settings.tun_enabled = None)?;
    clear_live_tun_override();
    schedule_tun_refresh(app);
    Ok(())
}

pub(crate) fn stopped_for_tun_reset(core: &super::CoreData) -> bool {
    use crate::kernel::commands::SessionHint;
    core.extension_session().is_none()
        && core.last_port().is_none()
        && SessionHint::sample(core) == Some(SessionHint::Stopped)
}

/// A restore-defaults action may only forget an already disabled device.
/// Neither an earlier controller read nor the receipt alone proves this.
#[tauri::command]
pub(crate) async fn reset_hosted_tun(
    app: AppHandle,
    window: tauri::WebviewWindow,
    run: Option<crate::kernel::commands::ExpectedRun>,
    expected_instance: u64,
) -> Result<(), String> {
    use super::core_process::{user_stop_count, user_stopped_since};
    use crate::kernel::{commands, prepared::native::startup};
    if !cfg!(any(windows, target_os = "macos", target_os = "linux"))
        || !commands::main_document(window.label(), &window.url().map_err(|_url| TUN_RETIRED)?)
    {
        return Err(TUN_RETIRED.to_owned());
    }
    let stop = user_stop_count();
    if let Some(expected) = run {
        if !startup::wait_for_device_publish(&app).await || user_stopped_since(stop) {
            return Err(TUN_RETIRED.to_owned());
        }
        return commands::write_bundled(app, window, expected, TUN_UNKNOWN, move |host, writer| {
            #[cfg(any(windows, target_os = "macos"))]
            crate::kernel::reload::require_ordinary_writer(host, None)?;
            if read_runtime_tun(writer) != Some(false)
                || !writer.current()
                || user_stopped_since(stop)
                || !host
                    .state::<super::CoreState>()
                    .0
                    .lock()
                    .is_ok_and(|core| core.instance_revision() == expected_instance)
            {
                return Err(TUN_UNKNOWN.to_owned());
            }
            reset_preference(host)
        })
        .await;
    }
    let start = super::CORE_START_LOCK
        .try_lock()
        .map_err(|_busy| TUN_RETIRED)?;
    let mode = super::subscription::lock_mode_for_user().await?;
    tokio::task::spawn_blocking(move || {
        let _start = start;
        let _mode = mode;
        let _config = crate::config_manager::lock_run_config_within(Duration::from_secs(3))?;
        // On Linux the mode flag can come from the last config on disk,
        // not a privileged process surviving the desktop's child slot.
        if (cfg!(any(windows, target_os = "macos")) && is_tun_mode())
            || is_tun_toggling()
            || !startup::stopped_reset_allowed(&app)
        {
            return Err(TUN_RETIRED.to_owned());
        }
        let state = app.state::<super::CoreState>();
        let core = state.0.lock().map_err(|_lock| TUN_RETIRED)?;
        if core.instance_revision() != expected_instance
            || !stopped_for_tun_reset(&core)
            || user_stopped_since(stop)
        {
            return Err(TUN_RETIRED.to_owned());
        }
        drop(core);
        reset_preference(&app)
    })
    .await
    .map_err(|_worker| TUN_UNKNOWN)?
}

/// The webview can disappear after the PATCH. Invalidate prior observations
/// before the GET, without holding the state mutex during controller I/O.
fn acknowledged_tun(
    state: &super::CoreState,
    expected: crate::kernel::state::RunRef,
    read: impl FnMut() -> Option<bool>,
) -> Result<Option<bool>, String> {
    #[cfg(target_os = "linux")]
    let bind = crate::kernel::guard::pending().then_some(crate::kernel::guard::sync_device);
    #[cfg(not(target_os = "linux"))]
    let bind =
        None::<fn(bool, Option<crate::kernel::supervisor::OwnedPid>) -> Result<(), &'static str>>;
    confirm_tun_patch(state, expected, read, bind)
}

fn confirm_tun_patch(
    state: &super::CoreState,
    expected: crate::kernel::state::RunRef,
    mut read: impl FnMut() -> Option<bool>,
    bind: Option<
        impl FnOnce(bool, Option<crate::kernel::supervisor::OwnedPid>) -> Result<(), &'static str>,
    >,
) -> Result<Option<bool>, String> {
    let publish = |value| {
        let mut core = crate::backend_event::lock_best_effort(&state.0);
        let applied = core
            .applied
            .as_mut()
            .filter(|config| config.run == expected)
            .ok_or(TUN_RETIRED)?;
        applied.record_tun_patch(value);
        drop(core);
        Ok::<_, &str>(())
    };
    publish(None)?;
    let mut actual = read();
    if let Some(bind_device) = bind {
        // A controller observation alone cannot confirm protected traffic.
        // Complete the retry here even if the originating WebView has gone.
        actual = actual.or_else(read);
        let owner = {
            let core = crate::backend_event::lock_best_effort(&state.0);
            if core.run_ref() != Some(expected) {
                return Err(TUN_RETIRED.to_owned());
            }
            core.process()
                .and_then(crate::kernel::supervisor::ManagedChild::identity)
        };
        if bind_device(actual.unwrap_or(false), owner).is_err() || actual.is_none() {
            let mut core = crate::backend_event::lock_best_effort(&state.0);
            if core.run_ref() != Some(expected) {
                return Err(TUN_RETIRED.to_owned());
            }
            core.mark_runtime_reload_unconfirmed();
            drop(core);
            return Err(TUN_UNKNOWN.to_owned());
        }
    }
    if actual.is_some() {
        publish(actual)?;
    }
    Ok(actual)
}

fn send_tun_patch(
    state: &super::CoreState,
    writer: &crate::kernel::control::Writer<'_>,
    enable: bool,
    on_unconfirmed: impl FnOnce(),
) -> Result<Option<bool>, String> {
    use crate::kernel::control::DispatchError;
    let request = zephyr_kernel::ClashDialect::Mihomo
        .patch_tun(enable)
        .ok_or(TUN_RETIRED)?;
    let expected = crate::backend_event::lock_best_effort(&state.0)
        .run_ref()
        .ok_or(TUN_RETIRED)?;
    match writer.send(&request, Duration::from_secs(5)) {
        Ok((status, _body)) if status.is_success() => {
            let result = acknowledged_tun(state, expected, || read_runtime_tun(writer));
            if result.as_ref().is_err_and(|error| error == TUN_UNKNOWN) {
                on_unconfirmed();
            }
            result
        }
        Ok((_status, _body)) => Err(TUN_REFUSED.to_owned()),
        Err(DispatchError::Unsent) => Err(TUN_RETIRED.to_owned()),
        Err(DispatchError::Unconfirmed) => {
            // A timed-out PATCH may still land. Revoke this delivery before unlocking.
            let mut core = crate::backend_event::lock_best_effort(&state.0);
            if core.run_ref() != Some(expected) {
                return Err(TUN_RETIRED.to_owned());
            }
            core.mark_runtime_reload_unconfirmed();
            drop(core);
            on_unconfirmed();
            Err(TUN_UNKNOWN.to_owned())
        }
    }
}

/// Serialize with handoff, mode recovery and config writes.
#[tauri::command]
pub(crate) async fn apply_runtime_tun(
    app: AppHandle,
    window: tauri::WebviewWindow,
    enable: bool,
    run: crate::kernel::commands::ExpectedRun,
) -> Result<Option<bool>, String> {
    use crate::kernel::commands;
    commands::write_bundled(app, window, run, TUN_UNKNOWN, move |host, writer| {
        require_inline_tun()?;
        #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
        crate::kernel::supervisor::federation::require_standalone(host)?;
        #[cfg(target_os = "linux")]
        crate::kernel::guard::ensure(host, enable)?;
        let state = host.state::<super::CoreState>();
        let result = send_tun_patch(&state, writer, enable, || {
            crate::speed_test::speed_test_cancel(None);
            crate::speed_test::lookup_exit_ip_cancel();
            crate::speed_test::notify_reloaded(host);
        });
        if result.is_ok() || result.as_ref().is_err_and(|error| error == TUN_UNKNOWN) {
            schedule_tun_refresh(host);
        }
        result
    })
    .await
    .map_err(|error| match error.as_str() {
        TUN_UNKNOWN | TUN_REFUSED | TUN_RETIRED | crate::kernel::guard::UNAVAILABLE => error,
        commands::STALE_WRITE => TUN_RETIRED.to_owned(),
        _ => tun_config_lock_error(&error),
    })
}

// The webview can vanish before the IPC returns. Queue the repaint from the
// native worker, but never wait for the menu thread under the lifecycle locks.
fn schedule_tun_refresh(host: &AppHandle) {
    let app = host.clone();
    drop(tauri::async_runtime::spawn_blocking(move || {
        refresh_tray_after_reconcile(&app);
    }));
}

/// TUN state the running core has confirmed after an override hot-reload,
/// kept apart from the saved `tun_enabled` preference.
///
/// An override script only rewrites the running config, so the state it
/// puts the core into is a fact about *this* core, not a preference the
/// user chose: recording it into `settings.json` would let it outlive
/// the script, because every later core start writes the preference back
/// into `run_config.yaml`. The confirmed state therefore lives only in
/// memory. Tray status reads it ahead of the saved preference, and it is
/// dropped whenever a TUN flow records a preference of its own, when a
/// core start generates a fresh running config, and when the core stops
/// — so it can never describe a core that is no longer running, nor a
/// state the user has since chosen themselves.
static LIVE_TUN_OVERRIDE: std::sync::Mutex<(Option<bool>, u64)> = std::sync::Mutex::new((None, 0));

/// Lock the live TUN override record: the value and its generation.
///
/// The generation is bumped on every publish or drop of the override.
/// Slow flows snapshot it before they wait on something (asking the
/// core what it applied, a macOS authorization dialog) and compare it
/// before acting on the snapshot afterwards: a different generation
/// means a newer confirmed state — or a preference record, which drops
/// the override — landed in between, and the snapshot's view of the
/// running core is no longer the latest word on it. The value and the
/// generation live under this one lock so a reader can never pair a
/// value with a generation it does not belong to: with the generation
/// in a separate atomic, a publish that lands between the value write
/// and the generation bump would hand out the new value under the old
/// generation, and a later generation check would then vouch for a
/// value it never belonged to.
fn lock_live_tun_override() -> std::sync::MutexGuard<'static, (Option<bool>, u64)> {
    LIVE_TUN_OVERRIDE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The current generation of the live TUN override record.
#[must_use]
pub fn live_tun_state_epoch() -> u64 {
    lock_live_tun_override().1
}

/// The live TUN override recorded for the running core, if any.
#[must_use]
pub fn live_tun_override() -> Option<bool> {
    lock_live_tun_override().0
}

/// The live TUN override together with the generation it belongs to.
///
/// Both fields are read under the record's one lock (see
/// [`lock_live_tun_override`]), so the pair is always consistent.
#[must_use]
pub fn live_tun_snapshot() -> (Option<bool>, u64) {
    *lock_live_tun_override()
}

/// Record the running core's confirmed TUN state as the live override.
pub fn set_live_tun_override(enabled: bool) {
    let mut guard = lock_live_tun_override();
    guard.0 = Some(enabled);
    guard.1 = guard.1.wrapping_add(1);
}

/// Drop the live TUN override, if one is recorded.
pub fn clear_live_tun_override() {
    let mut guard = lock_live_tun_override();
    guard.0 = None;
    guard.1 = guard.1.wrapping_add(1);
}

/// Set the live override to `value`, but only while its generation is
/// still `expected_epoch`. The check and the write share one critical
/// section under the record's own lock, so a writer that never holds
/// the settings lock (a core stop/start clearing the override) cannot
/// land between them and be overwritten by the older `value`.
fn compare_and_set_live_tun_override(value: Option<bool>, expected_epoch: u64) -> bool {
    let mut guard = lock_live_tun_override();
    if guard.1 != expected_epoch {
        return false;
    }
    guard.0 = value;
    guard.1 = guard.1.wrapping_add(1);
    true
}

/// Publish `enabled` as the live override, but only while its
/// generation is still `expected_epoch` and it does not already hold
/// that value. Check and write share one critical section, as in
/// [`compare_and_set_live_tun_override`]: republishing the held value
/// reports no change instead of bumping the generation for nothing.
fn publish_live_tun_override_if_current(enabled: bool, expected_epoch: u64) -> bool {
    let mut guard = lock_live_tun_override();
    if guard.1 != expected_epoch || guard.0 == Some(enabled) {
        return false;
    }
    guard.0 = Some(enabled);
    guard.1 = guard.1.wrapping_add(1);
    true
}

/// Drop the live override, but only while its generation is still
/// `expected_epoch` and one is recorded. Check and write share one
/// critical section, as in [`compare_and_set_live_tun_override`].
fn drop_live_tun_override_if_current(expected_epoch: u64) -> bool {
    let mut guard = lock_live_tun_override();
    if guard.1 != expected_epoch || guard.0.is_none() {
        return false;
    }
    guard.0 = None;
    guard.1 = guard.1.wrapping_add(1);
    true
}

/// Put back a snapshot of the live TUN override, but only while the
/// record's generation is still `expected_epoch`.
///
/// The check and the write are one critical section under the live
/// record's own lock (see [`compare_and_set_live_tun_override`]), so
/// they cannot interleave with any other publish or drop — including
/// the ones that never take the settings lock, like a core stop
/// clearing the override: a reconciliation that confirmed a newer
/// state for the still-running core in the meantime keeps its result,
/// and this older snapshot is dropped instead. The settings lock is
/// held as well, the same lock `record_tun_reconciled` publishes
/// under, so the two settings-locked paths stay ordered too.
/// Returns whether the snapshot was restored.
#[must_use]
pub fn restore_live_tun_override_if_current(
    app: &AppHandle,
    snapshot: Option<bool>,
    expected_epoch: u64,
) -> bool {
    let state = app.state::<crate::SettingsState>();
    let _guard = state
        .0
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    compare_and_set_live_tun_override(snapshot, expected_epoch)
}

use zephyr_core::config::tun::{
    extract_tun_enabled_from_yaml, update_tun_in_yaml as core_update_tun_in_yaml,
};

/// Update TUN enable setting in YAML config content using `zephyr_core`.
/// Returns updated content with TUN block modified or appended.
fn update_tun_in_yaml(content: &str, enable: bool) -> Result<String, String> {
    core_update_tun_in_yaml(content, enable).map_err(|e| e.to_string())
}

/// Returns the log file path for mihomo running in root TUN mode on macOS.
#[cfg(target_os = "macos")]
#[must_use]
pub fn get_tun_log_path() -> String {
    receipt::log_path(macos_root::uid())
}

#[cfg(not(target_os = "macos"))]
#[allow(dead_code)]
#[must_use]
pub fn get_tun_log_path() -> String {
    let temp = std::env::temp_dir();
    temp.join(format!("mihomo-tun-{}.log", std::process::id()))
        .to_string_lossy()
        .into_owned()
}

/// Marker the frontend uses to tell "the privileged script ran and the core did
/// not come up" apart from "authorization was cancelled".
///
/// It travels as the message because [`restart_core_as_root_cmd`] flattens
/// [`RootStartError`] to a string and the frontend keys off this value. Losing it
/// is not cosmetic: for those variants the script has already killed the user's
/// core, so the frontend must run its recovery rather than report a cancelled
/// authorization and leave a stopped core. The human-readable detail follows the
/// marker after a colon, so the frontend matches on the prefix.
pub const ROOT_START_FAILED_MARKER: &str = "root_start_failed";

/// Prefix of every `start_core` error from the macOS root TUN start path. The
/// launch flow retries without TUN only when the error carries it, so an
/// unrelated start failure never changes the saved TUN preference.
pub const TUN_START_FAILED_MARKER: &str = "tun_start_failed";

/// Part of a failed start's error when the root TUN core that start launched
/// is still running: its cleanup failed, so it was adopted and is tracked. A
/// core update does not put the old binary back under that running core.
pub const ROOT_CORE_STILL_RUNNING: &str = "a root TUN core is still running and is now tracked";

/// Typed error representing failure modes during root TUN core startup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RootStartError {
    Canceled(String),
    PrivilegeTimeout(String),
    ExecutionFailed(String),
    ScriptRanStartTimeout(String),
    ScriptRanPortBindTimeout(String),
}

impl RootStartError {
    #[must_use]
    pub const fn script_ran(&self) -> bool {
        matches!(
            self,
            Self::ScriptRanStartTimeout(_) | Self::ScriptRanPortBindTimeout(_)
        )
    }

    #[must_use]
    pub fn message(&self) -> &str {
        match self {
            Self::Canceled(msg)
            | Self::PrivilegeTimeout(msg)
            | Self::ExecutionFailed(msg)
            | Self::ScriptRanStartTimeout(msg)
            | Self::ScriptRanPortBindTimeout(msg) => msg,
        }
    }
}

impl std::fmt::Display for RootStartError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message())
    }
}

impl std::error::Error for RootStartError {}

impl From<String> for RootStartError {
    fn from(s: String) -> Self {
        Self::ExecutionFailed(s)
    }
}

/// Absence and observation failure have different recovery semantics. Never
/// restore an old config over an inaccessible, possibly live replacement.
#[cfg(target_os = "macos")]
pub(super) async fn managed_root(core_path: &std::path::Path) -> Result<Option<OwnedPid>, String> {
    let exe = core_path.to_owned();
    tokio::task::spawn_blocking(move || macos_root::recorded(&exe))
        .await
        .map_err(|err| format!("Cannot inspect kernel launch record: {err}"))?
}

/// A heartbeat must not block the webview or hold lifecycle locks across
/// receipt I/O. An unavailable, late or malformed record grants no access.
#[cfg(target_os = "macos")]
pub(crate) async fn current_root() -> Option<OwnedPid> {
    let exe = last_root_core_exe()?;
    let owner = tokio::time::timeout(Duration::from_secs(1), managed_root(&exe))
        .await
        .ok()?
        .ok()??;
    is_tun_mode().then_some(owner)
}

/// Write back the run config the still-running core was started with, after a
/// privileged restart failed without the script having run.
#[cfg(target_os = "macos")]
fn restore_run_config(
    config_file: &std::path::Path,
    original_config: &str,
    stop_epoch: u64,
    staged_candidate: Option<&std::sync::Mutex<Vec<u8>>>,
) {
    if let Err(e) = write_tun_config_tracking_candidate(
        config_file,
        original_config,
        stop_epoch,
        staged_candidate,
    ) {
        crate::emit_warn!(
            Config,
            CONFIG_PERSIST_FAILED,
            "Failed to restore run_config.yaml after the privileged start failed: {e}"
        );
    }
}

/// The privileged script exited with an error (the administrator dialog was
/// cancelled or authorization failed), so no root core was started and the
/// running core still uses the run config it was started with. Put that config
/// back: `run_config.yaml` was already rewritten with the requested TUN state
/// and secret, and the tray reads TUN status from it while a core runs.
#[cfg(target_os = "macos")]
fn root_script_failure(
    child: &mut std::process::Child,
    config_file: &std::path::Path,
    original_config: &str,
    stop_epoch: u64,
    staged_candidate: Option<&std::sync::Mutex<Vec<u8>>>,
    writer: Option<zephyr_kernel_install::BundledWriter>,
) -> RootStartError {
    restore_run_config(config_file, original_config, stop_epoch, staged_candidate);
    let mut err = String::new();
    if let Some(mut stderr) = child.stderr.take() {
        let _ = std::io::Read::read_to_string(&mut stderr, &mut err);
    }
    // Only the explicit Apple event cancellation code proves that the
    // authorization dialog was dismissed before the command was run.
    if err.trim_end().ends_with("(-128)") {
        if let Some(writer) = writer {
            let _ = writer.unsent();
        }
        return RootStartError::Canceled("canceled".to_owned());
    }
    if err.contains("canceled") || err.contains("User canceled") {
        RootStartError::Canceled("canceled".to_owned())
    } else if err.is_empty() {
        RootStartError::ExecutionFailed("osascript failed".to_owned())
    } else {
        RootStartError::ExecutionFailed("Privileged launch failed".to_owned())
    }
}

/// The authorization scripts of root starts that may still wait for the
/// administrator password, and whether the app is quitting: the quit ends
/// them, so a password entered after it cannot start a root core nothing
/// manages, and a start that would spawn one after the quit spawns none.
#[cfg(target_os = "macos")]
static PENDING_ROOT_SCRIPTS: std::sync::Mutex<(Vec<u32>, bool)> =
    std::sync::Mutex::new((Vec::new(), false));

/// Records one pending authorization script; dropping it forgets that one.
#[cfg(target_os = "macos")]
struct PendingRootScript(u32);

#[cfg(target_os = "macos")]
impl PendingRootScript {
    /// `child.try_wait()` under the record's lock: a script seen finished
    /// (reaped, so its pid may be reused) is forgotten before a quit can
    /// signal it.
    fn try_wait(
        &self,
        child: &mut std::process::Child,
    ) -> std::io::Result<Option<std::process::ExitStatus>> {
        let mut pending = PENDING_ROOT_SCRIPTS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let status = child.try_wait();
        if matches!(status, Ok(Some(_))) {
            pending.0.retain(|pid| *pid != self.0);
        }
        drop(pending);
        status
    }
}

#[cfg(target_os = "macos")]
impl Drop for PendingRootScript {
    fn drop(&mut self) {
        PENDING_ROOT_SCRIPTS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .0
            .retain(|pid| *pid != self.0);
    }
}

/// Spawns the authorization script and records it in one step, so a quit
/// either comes first (and nothing is spawned) or finds it and ends it.
#[cfg(target_os = "macos")]
fn spawn_recorded_root_script(
    command: &mut std::process::Command,
    stop_epoch: u64,
) -> std::io::Result<Option<(std::process::Child, PendingRootScript)>> {
    let mut pending = PENDING_ROOT_SCRIPTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if pending.1 || super::core_process::user_stopped_since(stop_epoch) {
        return Ok(None);
    }
    let child = command.spawn()?;
    let pid = child.id();
    pending.0.push(pid);
    drop(pending);
    Ok(Some((child, PendingRootScript(pid))))
}

/// At quit: ends the root starts' authorization scripts that still wait, so
/// none starts a root core after the app is gone, and no later start spawns
/// one. Called before the exit cleanup of root cores, which then stops one a
/// script already started.
#[cfg(target_os = "macos")]
pub fn cancel_pending_root_start() {
    let mut pending = PENDING_ROOT_SCRIPTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    pending.1 = true;
    for pid in pending.0.drain(..) {
        if let Ok(pid) = i32::try_from(pid) {
            // SAFETY: kill(2) takes plain integers and touches no memory. The
            // pid is the app's own script child, recorded only until it is
            // reaped (each reap forgets it first, under this same lock).
            unsafe {
                libc::kill(pid, libc::SIGKILL);
            }
        }
    }
}

/// Restart mihomo core with root privileges on macOS for TUN mode
/// This is required because creating /dev/utun devices needs root access
/// Return the controller credential and the owner verified at launch to the host.
#[cfg(target_os = "macos")]
pub async fn restart_core_as_root(
    app: &AppHandle,
    enable_tun: bool,
    stop_epoch: u64,
    staged_candidate: std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
) -> Result<(String, OwnedPid), RootStartError> {
    if !enable_tun {
        return Err(RootStartError::ExecutionFailed(
            "Expected a TUN launch".to_owned(),
        ));
    }
    restart_core_as_root_with_config(app, stop_epoch, RootDelivery::Installed(staged_candidate))
        .await
        .map(|(secret, _, owner)| (secret, owner))
}

#[cfg(target_os = "macos")]
enum RootDelivery {
    Installed(std::sync::Arc<std::sync::Mutex<Vec<u8>>>),
    Toggle {
        previous: std::sync::Arc<crate::kernel::state::AcceptedText>,
        checked: String,
        installed: zephyr_kernel_install::recovery::OrdinaryLaunch,
    },
}

#[cfg(target_os = "macos")]
async fn restart_core_as_root_with_config(
    app: &AppHandle,
    stop_epoch: u64,
    delivery: RootDelivery,
) -> Result<(String, String, OwnedPid), RootStartError> {
    let paths = resolve_app_paths(app)?;
    let core_path = get_core_exe_path(app)?;
    ensure_executable(&core_path)?;

    let launch_paths = zephyr_kernel::Kernel::default().paths(&core_path, &paths.core_dir);

    // Update TUN config in run_config.yaml before starting
    let config_file = paths.core_dir.join("run_config.yaml");
    // Without a run config there is nothing to switch TUN on in, and no secret:
    // the readiness probe could not tell our core from any unauthenticated
    // controller on the port. The core writes this file on every normal start.
    if !config_file.exists() {
        return Err(RootStartError::ExecutionFailed(
            "No running configuration found; start the core first".to_owned(),
        ));
    }

    let content = tokio::fs::read_to_string(&config_file)
        .await
        .map_err(|e| format!("Failed to read config: {e}"))?;

    let api_port = zephyr_core::process::parse_external_controller_port(content.clone());

    let (secret, updated, staged_candidate) = match delivery {
        RootDelivery::Installed(checked) => {
            let bytes = checked
                .lock()
                .map_err(|_lock| "Candidate unavailable".to_owned())?;
            let secret =
                super::root_candidate::credential(&content, &bytes).map_err(str::to_owned)?;
            drop(bytes);
            (secret, content.clone(), Some(checked))
        }
        RootDelivery::Toggle {
            previous,
            checked,
            installed,
        } => {
            installed
                .confirm(&paths.core_dir, &core_path)
                .map_err(|_io| "Kernel changed during TUN preflight".to_owned())?;
            if content != previous.delivered() {
                return Err(RootStartError::ExecutionFailed(
                    "Runtime configuration changed during TUN preflight".to_owned(),
                ));
            }
            let secret = zephyr_core::config::tun::extract_secret_from_yaml(&checked)
                .filter(|value| !value.is_empty())
                .ok_or_else(|| "Missing TUN credential".to_owned())?;
            (secret, checked, None)
        }
    };

    // Verify the previous launch before staging a replacement. An inaccessible
    // identity must leave the old configuration and process untouched.
    let uid = macos_root::uid();
    let helper = std::env::current_exe().map_err(|error| error.to_string())?;
    let previous = managed_root(&core_path).await?;
    let tracked = {
        let state = app.state::<super::CoreState>();
        let core = crate::backend_event::lock_best_effort(&state.0);
        core.process()
            .map(|child| {
                child
                    .identity()
                    .ok_or("Unverified running kernel".to_owned())
            })
            .transpose()?
    };
    let mut prefix = String::new();
    for target in previous.into_iter().chain(tracked) {
        prefix.push_str(&stop_command(target, &core_path, uid, &helper)?);
    }
    let script = privileged_script(&prefix, &launch_paths, uid, &helper)?;

    let reservation = crate::kernel::supervisor::pool::PrivilegedPool::prepare(
        &paths.app_data_dir.join("kernels"),
        &paths.core_dir,
        &updated,
    )?;
    // Ordinary starts already installed the checked bytes under the writer
    // guard. Never replace that file a second time before authorization.
    if staged_candidate.is_none() {
        let staging_path = config_file.clone();
        let staging_content = updated.clone();
        tokio::task::spawn_blocking(move || {
            let _reconcile = crate::prism::pipeline::acquire_reload_reconcile_lock();
            write_tun_config_unless_stopped(&staging_path, &staging_content, stop_epoch)
        })
        .await
        .map_err(|_join| "TUN staging task failed".to_owned())??;
    }

    let spawned = spawn_recorded_root_script(
        std::process::Command::new("/usr/bin/osascript")
            .arg("-e")
            .arg(&script)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped()),
        stop_epoch,
    );
    // Until the script is seen finished, a quit ends it.
    let (mut child, pending_script) = match spawned {
        Ok(Some(spawned)) => spawned,
        Ok(None) => {
            // A quit or Stop retired this launch: no authorization is asked for.
            restore_run_config(
                &config_file,
                &content,
                stop_epoch,
                staged_candidate.as_deref(),
            );
            return Err(RootStartError::ExecutionFailed(
                "The launch was cancelled; the root core was not started".to_owned(),
            ));
        }
        Err(e) => {
            restore_run_config(
                &config_file,
                &content,
                stop_epoch,
                staged_candidate.as_deref(),
            );
            return Err(RootStartError::ExecutionFailed(format!(
                "Failed to spawn osascript: {e}"
            )));
        }
    };

    // A root launch receipt proves process identity, but provides no wait
    // status for the kernel itself. Never seal its database on script exit.
    let pool_writer = reservation.dispatched();
    // Wait a bit for osascript to potentially show errors (like user cancel)
    tokio::time::sleep(std::time::Duration::from_millis(1000)).await;

    // Check if osascript exited quickly with an error (e.g., user canceled)
    match pending_script.try_wait(&mut child) {
        Ok(Some(status)) => {
            if !status.success() {
                return Err(root_script_failure(
                    &mut child,
                    &config_file,
                    &content,
                    stop_epoch,
                    staged_candidate.as_deref(),
                    pool_writer,
                ));
            }
        }
        Ok(None) => {
            // Still running, which is expected - password dialog is showing
        }
        Err(_) => {}
    }

    /// Consecutive 500ms polls, after the privileged script has exited, that see no
    /// new managed root PID.
    ///
    /// The script backgrounds the core and then exits, so the PID exists before
    /// `osascript` returns. A handful of polls without one is therefore enough to
    /// conclude the core started and immediately exited (typically a config error),
    /// and reporting that beats making the user wait out the full 30s window for a
    /// message that describes a timeout rather than the crash that actually
    /// happened.
    #[cfg(target_os = "macos")]
    const ROOT_START_POST_SCRIPT_POLL_LIMIT: u8 = 4;

    // Wait for osascript to finish and root mihomo to appear (poll for up to 30 seconds to allow time for password entry)
    let mut started = None;
    let mut script_finished = false;
    // Consecutive polls that saw a finished script and no new root process.
    let mut polls_after_script_finished = 0_u8;
    for _ in 0..60 {
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;

        if !script_finished {
            match pending_script.try_wait(&mut child) {
                Ok(Some(status)) => {
                    if !status.success() {
                        return Err(root_script_failure(
                            &mut child,
                            &config_file,
                            &content,
                            stop_epoch,
                            staged_candidate.as_deref(),
                            pool_writer,
                        ));
                    }
                    script_finished = true;
                }
                Ok(None) => {
                    // Password dialog is still showing or script is still executing,
                    // but child may already have started mihomo in background.
                }
                Err(_) => {}
            }
        }

        // Receipt publication precedes exec. While osascript is pending a
        // transient image mismatch is neither readiness nor evidence of exit.
        let Ok(current) = managed_root(&core_path).await else {
            polls_after_script_finished = 0;
            continue;
        };
        let new_root_running = current.is_some() && current != previous;
        // Do not send the new secret to a listener left over from a previous
        // launch. Receipt publication alone cannot identify the accepted TCP
        // connection. Recheck the same owner after both challenges.
        let ready_now = new_root_running
            && (api_port == 0
                || crate::kernel::control::ready::root_health(
                    current,
                    api_port,
                    &secret,
                    Duration::from_millis(500),
                )
                .await)
            && managed_root(&core_path).await.as_ref() == Ok(&current);
        if ready_now {
            started = current;
            break;
        }

        // Once the script has exited, the managed root PID it launched already
        // exists (the script backgrounds the core and then exits), so a few
        // consecutive polls with no new PID mean the core started and exited
        // again — almost always a config error. Continuing to poll would keep
        // the user waiting out the full 30s only to be told the core "failed to
        // start within 30 seconds", which does not describe a crash at all.
        if script_finished {
            if new_root_running {
                // The core is up but its API is not answering yet; keep waiting.
                polls_after_script_finished = 0;
            } else {
                polls_after_script_finished = polls_after_script_finished.saturating_add(1);
                if polls_after_script_finished >= ROOT_START_POST_SCRIPT_POLL_LIMIT {
                    break;
                }
            }
        }
    }

    if started.is_some() {
        if script_finished {
            drop(pending_script);
        } else {
            // Reaped on a blocking thread; it stays recorded (a quit may
            // still end it) until a reap under the record's lock forgets it.
            tokio::task::spawn_blocking(move || loop {
                match pending_script.try_wait(&mut child) {
                    Ok(None) => std::thread::sleep(std::time::Duration::from_millis(100)),
                    Ok(Some(_)) | Err(_) => break,
                }
            });
        }
    } else {
        // Kill osascript if still running and reap child on a blocking thread
        let exited_ok = tokio::task::spawn_blocking(move || {
            if let Ok(Some(status)) = pending_script.try_wait(&mut child) {
                return status.success();
            }
            let _ = child.kill();
            // Killed but not reaped, its pid is not reused: forgetting it
            // now leaves a quit nothing it could signal by mistake.
            drop(pending_script);
            child.wait().map(|s| s.success()).unwrap_or(false)
        })
        .await
        .unwrap_or(false);
        let script_finished = script_finished || exited_ok;

        // Brief grace wait to check if root core appeared just as timeout hit
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        let current = managed_root(&core_path)
            .await
            .map_err(RootStartError::ScriptRanStartTimeout)?;
        let new_root_present = current.is_some() && current != previous;

        if new_root_present {
            // The new launch appeared at the deadline. Pin that exact receipt.
            started = current;
        } else if script_finished {
            // Never terminate a predecessor or a later arrival on this path.
            if current.is_none() {
                set_tun_mode(false);
            }
            return Err(RootStartError::ScriptRanStartTimeout(
                if polls_after_script_finished >= ROOT_START_POST_SCRIPT_POLL_LIMIT {
                    // The script completed and left no core behind: it started
                    // and exited again. Name that, rather than the 30s timeout
                    // the user did not actually wait out.
                    "Root mihomo was launched but exited immediately (check the core log for a configuration error)".to_owned()
                } else {
                    "Root mihomo failed to start within 30 seconds".to_owned()
                },
            ));
        } else {
            // osascript never exited within the poll window. Before reporting a
            // privilege timeout (which callers treat as "the script never
            // ran"), poll the managed root PIDs for a bounded window: a
            // last-moment authorization can have run the privileged script
            // (kill + core start) while osascript itself is still waiting to
            // exit. The script itself sleeps 0.3s before launching the core.
            //
            // A newly appearing PID is the positive signal, but its absence is
            // not proof the script never ran: if the relaunched core failed to
            // come up, the script still killed the old root core. Disappearance
            // of a previously running PID is therefore treated as "the script
            // ran" too, so the caller does not restore the previous run state
            // on top of a core that is already gone.
            let mut transition = None;
            for _ in 0..6 {
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                let observed = managed_root(&core_path)
                    .await
                    .map_err(RootStartError::ScriptRanStartTimeout)?;
                if observed != previous {
                    // A new PID or a departed predecessor proves a transition.
                    transition = Some(observed);
                    break;
                }
            }
            if let Some(observed) = transition {
                // The script ran: treat it as the start-timeout path so the
                // caller does not restore the previous run config while a root
                // core with the new config is running.
                let core_path_for_kill = core_path.clone();
                let kill_res = tokio::task::spawn_blocking(move || {
                    stop_failed_launch(&core_path_for_kill, observed)
                })
                .await;
                if kill_res.ok().and_then(Result::ok).is_some() {
                    set_tun_mode(false);
                }
                return Err(RootStartError::ScriptRanStartTimeout(
                    "Root mihomo failed to start within 30 seconds".to_owned(),
                ));
            }
            // The script never ran, so the running core still uses the old config.
            restore_run_config(
                &config_file,
                &content,
                stop_epoch,
                staged_candidate.as_deref(),
            );
            return Err(RootStartError::PrivilegeTimeout(
                "osascript failed: timed out waiting for administrator privileges".to_owned(),
            ));
        }
    }

    // Bind the final readiness check to the same new process on both sides
    // of authentication. Never trust a replacement that arrived mid-probe.
    let mut bound = None;
    for _ in 0..10 {
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        let before = managed_root(&core_path)
            .await
            .map_err(RootStartError::ScriptRanPortBindTimeout)?;
        if !receipt::confirms(started, before) {
            break;
        }
        if api_port == 0
            || crate::kernel::control::ready::root_health(
                before,
                api_port,
                &secret,
                std::time::Duration::from_millis(500),
            )
            .await
        {
            if before
                == managed_root(&core_path)
                    .await
                    .map_err(RootStartError::ScriptRanPortBindTimeout)?
            {
                bound = before;
            }
            break;
        }
    }
    let Some(owner) = bound else {
        let core_path_for_kill = core_path.clone();
        let kill_res =
            tokio::task::spawn_blocking(move || stop_failed_launch(&core_path_for_kill, started))
                .await;
        if kill_res.ok().and_then(Result::ok).is_some() {
            set_tun_mode(false);
        }
        return Err(RootStartError::ScriptRanPortBindTimeout(
            "Root mihomo started but its controller did not answer in time".to_owned(),
        ));
    };

    // Mark TUN mode as active
    set_tun_mode(true);
    // Remember which executable this root core runs, so later cleanup can
    // still identify it if the binary is replaced or removed.
    record_root_core_exe(&core_path);

    Ok((secret, updated, owner))
}

/// On non-macOS platforms, this is a no-op
#[cfg(not(target_os = "macos"))]
#[allow(dead_code)]
pub fn restart_core_as_root(
    _app: &AppHandle,
    _enable_tun: bool,
    _stop_epoch: u64,
    _staged_candidate: std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
) -> Result<String, RootStartError> {
    Ok(String::new())
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use serde_yaml::Value as YamlValue;
    use zephyr_core::config::tun::ensure_dns_hijack_entries;

    #[test]
    fn tun_config_lock_poison_is_not_reported_as_contention() {
        assert!(
            tun_config_lock_error(crate::config_manager::RUN_CONFIG_BUSY)
                .starts_with("TUN_UPDATE_BUSY:")
        );
        let poison = format!(
            "{}: Run config lock poisoned: another task failed",
            crate::config_manager::RUN_CONFIG_POISONED
        );
        assert_eq!(
            tun_config_lock_error(&poison),
            format!("TUN_UPDATE_POISONED: {poison}")
        );
    }

    #[test]
    fn a_retired_tun_edit_cannot_recreate_the_runtime_file() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("run_config.yaml");
        let stale = super::super::core_process::user_stop_count().wrapping_sub(1);
        assert!(write_tun_config_unless_stopped(&path, "tun: {enable: true}", stale).is_err());
        assert!(!path.exists());
        std::fs::write(&path, "replacement").unwrap();
        assert!(write_tun_config_unless_stopped(&path, "old backup", stale).is_err());
        assert_eq!(std::fs::read_to_string(path).unwrap(), "replacement");
    }

    #[test]
    fn tun_staging_tracks_only_successfully_published_bytes() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("run_config.yaml");
        let candidate = std::sync::Mutex::new(b"initial".to_vec());
        let epoch = super::super::core_process::user_stop_count();
        write_tun_config_tracking_candidate(&path, "updated", epoch, Some(&candidate)).unwrap();
        assert_eq!(*candidate.lock().unwrap(), b"updated");
        let stale = epoch.wrapping_sub(1);
        assert!(
            write_tun_config_tracking_candidate(&path, "stale", stale, Some(&candidate)).is_err()
        );
        assert_eq!(*candidate.lock().unwrap(), b"updated");
        assert_eq!(std::fs::read_to_string(path).unwrap(), "updated");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn root_failure_restoration_updates_the_outer_rollback_candidate() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("run_config.yaml");
        let candidate = std::sync::Mutex::new(b"initial".to_vec());
        let epoch = super::super::core_process::user_stop_count();
        write_tun_config_tracking_candidate(&path, "staged", epoch, Some(&candidate)).unwrap();
        restore_run_config(&path, "original", epoch, Some(&candidate));
        assert_eq!(*candidate.lock().unwrap(), b"original");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "original");
        restore_run_config(&path, "stale", epoch.wrapping_sub(1), Some(&candidate));
        assert_eq!(*candidate.lock().unwrap(), b"original");
        assert_eq!(std::fs::read_to_string(path).unwrap(), "original");
    }

    #[test]
    fn tun_reset_requires_a_confirmed_empty_slot() {
        let mut core = super::super::CoreData::new();
        assert!(stopped_for_tun_reset(&core));
        core.set_last_port(Some(9090));
        assert!(!stopped_for_tun_reset(&core));
        core.set_last_port(None);
        core.set_started_at(Some(std::time::Instant::now()));
        assert!(!stopped_for_tun_reset(&core));
        core.set_started_at(None);
        core.mark_runtime_reload_unconfirmed();
        assert!(!stopped_for_tun_reset(&core));
    }

    #[test]
    fn tun_evidence_requires_the_exact_boolean_in_a_complete_response() {
        let enabled = br#"{"tun":{"enable":true}}"#;
        assert_eq!(reported_tun_value(enabled), Some(true));
        assert_eq!(
            reported_tun_value(br#"{"tun":{"enable":false}}"#),
            Some(false)
        );
        for invalid in [
            "{}",
            r#"{"tun":{"enable":"true"}}"#,
            r#"{"tun":{"enable":true}"#,
        ] {
            assert_eq!(reported_tun_value(invalid.as_bytes()), None);
        }
    }

    #[test]
    fn observed_device_precedes_ordinary_launch_suppression_only_while_running() {
        use crate::tray::TrayTun;
        use zephyr_kernel::control::{Fact, RuntimeFacts};
        let mut core = super::super::CoreData::new();
        for (fact, shown) in [(Fact::Expected(true), false), (Fact::Observed(true), true)] {
            core.set_runtime_facts(RuntimeFacts {
                tun_enabled: fact,
                ..RuntimeFacts::UNKNOWN
            });
            let status = |running| TrayTun::snapshot(&core, running).resolve(|| None, || false);
            assert_eq!(status(true), Some(shown));
            assert_eq!(status(false), Some(false));
        }
    }

    #[test]
    fn protected_patch_retries_readback_and_never_publishes_an_unbound_device() {
        let mut core = super::super::CoreData::new();
        core.set_confirmed_runtime_config(Some("tun: {enable: false}".to_owned()));
        let run = core.run_ref().unwrap();
        let state = super::super::CoreState(std::sync::Mutex::new(core));
        let mut reads = [None, Some(true)].into_iter();
        let result = confirm_tun_patch(
            &state,
            run,
            || reads.next().unwrap(),
            Some(|enabled: bool, _| {
                assert!(enabled);
                assert_eq!(
                    state
                        .0
                        .lock()
                        .unwrap()
                        .runtime_facts()
                        .tun_enabled
                        .confirmed(),
                    None
                );
                Ok(())
            }),
        );
        assert_eq!(result, Ok(Some(true)));
        let result = confirm_tun_patch(&state, run, || Some(true), Some(|_, _| Err("attach")));
        assert_eq!(result.unwrap_err(), TUN_UNKNOWN);
        assert!(state.0.lock().unwrap().runtime_reload_unconfirmed());
    }

    #[test]
    fn acknowledged_tun_hides_prior_facts_until_native_readback() {
        use crate::tray::TrayTun;
        use zephyr_kernel::control::{Fact, RuntimeFacts};
        let mut core = super::super::CoreData::new();
        core.set_confirmed_runtime_config(Some("tun: {enable: false}".to_owned()));
        core.set_runtime_facts(RuntimeFacts {
            tun_enabled: Fact::Kernel(false),
            ..RuntimeFacts::UNKNOWN
        });
        let run = core.run_ref().unwrap();
        let state = super::super::CoreState(std::sync::Mutex::new(core));
        let facts = || state.0.lock().unwrap().runtime_facts().tun_enabled;
        let tray = || TrayTun::snapshot(&state.0.lock().unwrap(), true);
        assert_eq!(tray(), TrayTun::Running);
        for value in [Some(true), None, Some(false)] {
            let observed = acknowledged_tun(&state, run, || {
                assert_eq!(facts(), Fact::Unknown);
                assert_eq!(tray(), TrayTun::Patched(None));
                value
            });
            assert_eq!(observed, Ok(value));
            assert_eq!(tray(), TrayTun::Patched(value));
            assert_eq!(facts(), value.map_or(Fact::Unknown, Fact::Kernel));
            assert_eq!(state.0.lock().unwrap().run_ref(), Some(run));
        }
        let retired = confirm_tun_patch(
            &state,
            run,
            || {
                state
                    .0
                    .lock()
                    .unwrap()
                    .set_confirmed_runtime_config(Some("rules: []".to_owned()));
                Some(true)
            },
            Some(|_, _| panic!("retired owner")),
        );
        assert_eq!(retired.unwrap_err(), TUN_RETIRED);
        assert_eq!(tray(), TrayTun::Running);
        assert!(state
            .0
            .lock()
            .unwrap()
            .applied()
            .unwrap()
            .tun_patch
            .is_none());
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    #[ignore = "requires bench/kernel/tun_patch.sh and the pinned mihomo build"]
    async fn official_tun_patch_without_webview() -> std::io::Result<()> {
        use crate::kernel::{
            control::{ClashApi, Writer},
            supervisor::bundled::{tests::switch_fixture, Capture},
        };
        use std::{fs, sync::Mutex};
        let parent = std::env::var_os("ZEPHYR_PARENT_NET").expect("use tun_patch.sh");
        assert_ne!(fs::read_link("/proc/self/ns/net")?.as_os_str(), parent);
        let home = tempfile::tempdir()?;
        let core = switch_fixture(home.path(), 1, false, 1).await?;
        let state = super::super::CoreState(Mutex::new(core));
        tokio::task::spawn_blocking(move || {
            let core = state.0.lock().unwrap();
            let run = core.run_ref().unwrap();
            let peer = core.process().unwrap().primary_peer(run);
            let port = core.last_port().unwrap();
            let secret = core.last_secret().to_owned();
            drop(core);
            let current = || state.0.lock().unwrap().run_ref() == Some(run);
            let writer = Writer::new(ClashApi::new(port, &secret), &peer, &current);
            let interfaces = || {
                fs::read_to_string("/proc/net/dev")
                    .unwrap()
                    .lines()
                    .skip(2)
                    .count()
            };
            assert_eq!(interfaces(), 1);
            assert_eq!(read_runtime_tun(&writer), Some(false));
            for enable in [true, false] {
                let observed = send_tun_patch(&state, &writer, enable, || {});
                assert_eq!(observed, Ok(Some(enable)));
                let core = state.0.lock().unwrap();
                assert_eq!(core.runtime_facts().tun_enabled.confirmed(), Some(enable));
                assert_eq!(
                    crate::tray::TrayTun::snapshot(&core, true),
                    crate::tray::TrayTun::Patched(Some(enable))
                );
                assert_eq!(Capture::read(&core).is_some(), !enable);
                drop(core);
                // The controller can acknowledge shutdown before Linux
                // unregisters the interface. Never send a second PATCH.
                let expected = 1 + usize::from(enable);
                let deadline = std::time::Instant::now() + Duration::from_secs(3);
                while interfaces() != expected && std::time::Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(20));
                }
                assert_eq!(interfaces(), expected);
                assert!(current());
            }
        })
        .await
        .unwrap();
        Ok(())
    }

    #[test]
    fn recording_tun_replaces_tagged_enable_keys() {
        let source = "tun: {!custom enable: false, dns-hijack: ['any:53']}\n";
        let updated = record_tun_in_yaml(source, true).unwrap();
        let actual: serde_yaml::Value = serde_yaml::from_str(&updated).unwrap();
        assert_eq!(actual["tun"]["enable"], true);
        assert_eq!(actual["tun"]["dns-hijack"][0], "any:53");
        assert_eq!(actual["tun"].as_mapping().unwrap().len(), 2);
    }

    #[test]
    fn saving_runtime_tun_requires_a_valid_existing_config() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("run_config.yaml");
        assert!(save_runtime_tun(directory.path(), true).is_err());
        assert!(!path.exists());

        let invalid = "tun: []\n";
        std::fs::write(&path, invalid).unwrap();
        assert!(save_runtime_tun(directory.path(), true).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), invalid);

        std::fs::write(&path, "tun: {enable: false}\nmode: rule\n").unwrap();
        for enable in [true, false] {
            save_runtime_tun(directory.path(), enable).unwrap();
            let saved: YamlValue =
                serde_yaml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
            assert_eq!(saved["tun"]["enable"], enable);
            assert_eq!(saved["mode"], "rule");
        }
    }

    #[test]
    fn recording_tun_changes_no_other_tun_fields() {
        let source = "tun: {enable: false, dns-hijack: ['any:53']}\nrules: ['MATCH,DIRECT']\n";
        let updated = record_tun_in_yaml(source, true).unwrap();
        let actual: serde_yaml::Value = serde_yaml::from_str(&updated).unwrap();
        let mut expected: serde_yaml::Value = serde_yaml::from_str(source).unwrap();
        expected["tun"]["enable"] = serde_yaml::Value::Bool(true);
        assert_eq!(actual, expected);
    }

    #[test]
    fn tun_writes_wait_for_replacement_after_an_unknown_reload() {
        let mut core = super::super::CoreData::new();
        let instance = std::time::Instant::now();
        core.set_started_at(Some(instance));
        assert!(require_confirmed_tun_runtime(&core).is_ok());
        core.mark_runtime_reload_unconfirmed();
        assert!(require_confirmed_tun_runtime(&core)
            .unwrap_err()
            .starts_with("TUN_UPDATE_UNCONFIRMED:"));
        core.set_started_at(Some(instance + Duration::from_secs(1)));
        assert!(require_confirmed_tun_runtime(&core).is_ok());
    }

    #[test]
    fn tun_records_require_the_observed_native_instance() {
        let mut core = super::super::CoreData::new();
        let stopped = core.instance_revision();
        assert!(require_current_tun_record(&core, Some(stopped), false).is_ok());
        assert!(require_current_tun_record(&core, Some(stopped), true).is_err());
        core.set_last_port(Some(9090));
        let first = std::time::Instant::now();
        core.set_started_at(Some(first));
        let running = core.instance_revision();
        assert_ne!(running, stopped);
        assert!(require_current_tun_record(&core, Some(stopped), false).is_err());
        assert!(require_current_tun_record(&core, Some(running), true).is_ok());
        assert!(require_current_tun_record(&core, None, true).is_err());
        core.set_started_at(Some(first));
        assert_eq!(core.instance_revision(), running);
        core.set_started_at(Some(first + Duration::from_secs(1)));
        assert!(require_current_tun_record(&core, Some(running), false).is_err());
        core.set_last_port(None);
        core.set_started_at(None);
        assert!(require_current_tun_record(&core, Some(running), false).is_err());
        assert!(require_current_tun_record(&core, Some(core.instance_revision()), false).is_ok());
    }

    /// Assert that every `"` inside an `AppleScript` `do shell script "..."`
    /// literal is escaped as `\"` (a bare `"` would end the literal early and
    /// make `osascript` fail with a syntax error).
    fn assert_applescript_quotes_escaped(script: &str) {
        let open = script
            .find("do shell script \"")
            .expect("script must open the AppleScript literal");
        let close = script
            .rfind("\" with administrator privileges")
            .expect("script must close the AppleScript literal");
        assert!(open < close, "AppleScript literal delimiters out of order");
        let literal = &script[open + "do shell script \"".len()..close];
        let mut escaped = false;
        for ch in literal.chars() {
            assert!(
                ch != '"' || escaped,
                "unescaped double quote inside AppleScript literal: {script}"
            );
            escaped = if ch == '\\' { !escaped } else { false };
        }
    }

    #[test]
    fn privileged_signals_require_cwd_image_and_native_birth_time() {
        let exe = std::path::Path::new("/managed's dir/zephyr-mihomo");
        let helper =
            std::path::Path::new("/Applications/User's \"Zephyr\".app/Contents/MacOS/Zephyr");
        let command = stop_command(
            OwnedPid {
                pid: 42,
                started_at: 123456789,
            },
            exe,
            501,
            helper,
        )
        .unwrap();
        let script = stop_script(&command);
        assert_applescript_quotes_escaped(&script);
        let before = command.split_once("kill -TERM 42").unwrap().0;
        assert!(before.contains("/usr/sbin/lsof -a -p 42 -d cwd"));
        assert!(before.contains("/bin/ps -ww -p 42 -o comm="));
        assert!(before.contains("--kernel-process-time 42"));
        assert!(before.ends_with("= '123456789' ] && "));
        assert!(before.contains("/usr/bin/sudo -n -u '#501' -- "));
        assert!(stop_command(
            OwnedPid {
                pid: 1,
                started_at: 123
            },
            exe,
            501,
            helper
        )
        .is_err());
        assert!(stop_command(
            OwnedPid {
                pid: 42,
                started_at: 0
            },
            exe,
            501,
            helper
        )
        .is_err());
        assert!(record_and_exec(0, helper).is_err());
        let wrapper = record_and_exec(501, helper).unwrap();
        assert_applescript_quotes_escaped(&format!(
            "do shell script \"{wrapper}\" with administrator privileges"
        ));
        assert!(wrapper.contains("/private/var/run/zephyr-501.kernel"));
        assert!(wrapper.contains("/bin/mv -f"));
        assert!(wrapper.contains("exec "));
    }

    #[cfg(unix)]
    #[test]
    fn privileged_stop_waits_for_exit_without_modifying_other_routes() {
        let exe = std::path::Path::new("/managed/core");
        let target = OwnedPid {
            pid: 42,
            started_at: 123,
        };
        let body = stop_command(target, exe, 501, std::path::Path::new("/helper")).unwrap();
        let script = stop_script(&body);
        let shell = script
            .strip_prefix("do shell script \"")
            .unwrap()
            .strip_suffix("\" with administrator privileges")
            .unwrap()
            .replace("\\\"", "\"")
            .replace("/bin/ps -ww -p 42 -o comm=", "printf /managed/core")
            .replace("/usr/sbin/lsof -a -p 42 -d cwd -Fn", "printf n/managed")
            .replace(
                "/usr/bin/sudo -n -u '#501' -- '/helper' --kernel-process-time 42",
                "printf %s \"$birth\"",
            )
            .replace("/bin/ps -p 42 -o stat=", "printf %s \"$state\"")
            .replace("/bin/sleep 0.1", ":")
            .replace("kill -", "mock_signal -");
        assert!(!shell.contains("route"));
        assert!(!shell.contains("kill "));
        assert!(!shell.contains("sudo"));
        // Normal shutdown and failed-start cleanup share the same script.
        // Neither a route that predates startup nor a new VPN taking over a
        // prefix can be inferred to belong to the process being stopped.
        let run = |birth: &str, state: &str| {
            std::process::Command::new("/bin/sh")
                .arg("-c")
                .arg(format!(
                    r#"mock_signal() {{
                        case "$1:$2" in
                            -0:42) [ "$state" != gone ] ;;
                            -TERM:42) echo TERM; if [ "$state" = clean ]; then state=gone; fi ;;
                            *) echo unexpected; exit 1 ;;
                        esac
                    }}
                    {shell}"#
                ))
                .env("birth", birth)
                .env("state", state)
                .output()
                .unwrap()
        };
        for (birth, state, success, signalled) in [
            ("123", "clean", true, true),
            ("123", "gone", true, false),
            ("123", "Z", true, true),
            ("123", "S", false, true),
            ("456", "clean", false, false),
        ] {
            let output = run(birth, state);
            assert_eq!(output.status.success(), success, "{state}: {output:?}");
            assert_eq!(
                output.stdout,
                if signalled { "TERM\n" } else { "" }.as_bytes()
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn privileged_wrapper_preserves_pid_and_arguments_or_fails_before_exec() {
        // Exercise the actual shell quoting with a stand-in for the timestamp
        // probe. No elevated command, administrator prompt or kernel is run.
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("launch record");
        let receipt_file = shell_escape_single(path.to_str().unwrap());
        let wrapper = record_and_exec(501, std::path::Path::new("/dir's name/Zephyr"))
            .unwrap()
            .replace(&receipt::receipt_path(501), &receipt_file)
            .replace(
                r#"/usr/bin/sudo -n -u \"$2\" -- \"$3\" --kernel-process-time $$"#,
                r#"printf %s \"$TEST_BIRTH\""#,
            )
            .replace("\\\\", "\\")
            .replace("\\\"", "\"");
        assert!(!wrapper.contains("/usr/bin/sudo"));
        let run = |token: &str| {
            std::process::Command::new("/bin/sh")
                .args([
                    "-c",
                    &format!(r#"{wrapper} /bin/sh -c 'echo $$ "$1"' test 'literal $1'"#),
                ])
                .env("TEST_BIRTH", token)
                .output()
                .unwrap()
        };
        for bad in ["", "0", "123 456", "1;false"] {
            assert!(!run(bad).status.success());
            assert!(!path.exists());
        }
        let output = run("123456789");
        assert!(output.status.success(), "{:?}", output.stderr);
        let record = receipt::parse(&std::fs::read_to_string(path).unwrap()).unwrap();
        assert_eq!(record.started_at, 123456789);
        assert_eq!(
            String::from_utf8(output.stdout).unwrap(),
            format!("{} literal $1\n", record.pid)
        );
    }

    #[test]
    fn test_shell_escape_single_covers_quotes_and_backslashes() {
        // The same escaping the TUN restart script uses for its paths: shell
        // escaping first, then AppleScript escaping, so the output is what
        // appears inside the `do shell script "..."` literal.
        assert_eq!(shell_escape_single("/opt/core"), "/opt/core");
        // `'` becomes the shell `'\''` idiom, whose backslash is then doubled
        // for AppleScript.
        assert_eq!(shell_escape_single("/opt/it's"), "/opt/it'\\\\''s");
        assert_eq!(shell_escape_single("C:\\core"), "C:\\\\core");
        assert_eq!(shell_escape_single("/opt/a\"b"), "/opt/a\\\"b");
    }

    // Helper to extract dns-hijack values from YAML string
    fn extract_dns_hijack(content: &str) -> Option<Vec<String>> {
        let yaml = serde_yaml::from_str::<YamlValue>(content).ok()?;
        let mapping = yaml.as_mapping()?;
        let tun = mapping
            .get(YamlValue::String("tun".to_owned()))?
            .as_mapping()?;
        let hijack = tun
            .get(YamlValue::String("dns-hijack".to_owned()))?
            .as_sequence()?;
        hijack
            .iter()
            .map(|v| v.as_str().map(std::borrow::ToOwned::to_owned))
            .collect()
    }

    #[test]
    fn test_live_tun_override_roundtrip() {
        // The live override is a plain in-memory record: set, read back,
        // and clear. It starts empty in a fresh process; other tests do
        // not touch it, so the sequence cannot race them.
        clear_live_tun_override();
        assert_eq!(live_tun_override(), None);
        set_live_tun_override(true);
        assert_eq!(live_tun_override(), Some(true));
        set_live_tun_override(false);
        assert_eq!(live_tun_override(), Some(false));
        clear_live_tun_override();
        assert_eq!(live_tun_override(), None);
    }

    #[test]
    fn test_update_tun_enable_no_tun_section() {
        // Case: no tun section at all
        let content = "proxies:\n  - name: test\n";
        let updated = update_tun_in_yaml(content, true).expect("YAML update should succeed");

        let hijack = extract_dns_hijack(&updated).expect("should have dns-hijack");
        assert!(hijack.contains(&"any:53".to_owned()));
        assert!(hijack.contains(&"tcp://any:53".to_owned()));
    }

    #[test]
    fn test_update_tun_enable_no_dns_hijack() {
        // Case: tun exists but no dns-hijack
        let content = "tun:\n  enable: false\n  stack: system\n";
        let updated = update_tun_in_yaml(content, true).expect("YAML update should succeed");

        let hijack = extract_dns_hijack(&updated).expect("should have dns-hijack");
        assert!(hijack.contains(&"any:53".to_owned()));
        assert!(hijack.contains(&"tcp://any:53".to_owned()));
    }

    #[test]
    fn test_update_tun_enable_empty_dns_hijack() {
        // Case: dns-hijack: []
        let content = "tun:\n  enable: false\n  dns-hijack: []\n";
        let updated = update_tun_in_yaml(content, true).expect("YAML update should succeed");

        let hijack = extract_dns_hijack(&updated).expect("should have dns-hijack");
        assert!(hijack.contains(&"any:53".to_owned()));
        assert!(hijack.contains(&"tcp://any:53".to_owned()));
    }

    #[test]
    fn test_update_tun_enable_partial_dns_hijack_udp_only() {
        // Case: dns-hijack: [any:53] - missing TCP
        let content = "tun:\n  enable: false\n  dns-hijack:\n    - any:53\n";
        let updated = update_tun_in_yaml(content, true).expect("YAML update should succeed");

        let hijack = extract_dns_hijack(&updated).expect("should have dns-hijack");
        assert!(hijack.contains(&"any:53".to_owned()));
        assert!(hijack.contains(&"tcp://any:53".to_owned()));
    }

    #[test]
    fn test_update_tun_enable_partial_dns_hijack_tcp_only() {
        // Case: dns-hijack: [tcp://any:53] - missing UDP
        let content = "tun:\n  enable: false\n  dns-hijack:\n    - tcp://any:53\n";
        let updated = update_tun_in_yaml(content, true).expect("YAML update should succeed");

        let hijack = extract_dns_hijack(&updated).expect("should have dns-hijack");
        assert!(hijack.contains(&"any:53".to_owned()));
        assert!(hijack.contains(&"tcp://any:53".to_owned()));
    }

    #[test]
    fn test_update_tun_enable_complete_dns_hijack_unchanged() {
        // Case: dns-hijack already complete - should not duplicate
        let content = "tun:\n  enable: false\n  dns-hijack:\n    - any:53\n    - tcp://any:53\n";
        let updated = update_tun_in_yaml(content, true).expect("YAML update should succeed");

        let hijack = extract_dns_hijack(&updated).expect("should have dns-hijack");
        assert_eq!(hijack.len(), 2);
        assert!(hijack.contains(&"any:53".to_owned()));
        assert!(hijack.contains(&"tcp://any:53".to_owned()));
    }

    #[test]
    fn test_update_tun_enable_dns_hijack_wrong_type() {
        // Case: dns-hijack is a string instead of sequence - should replace
        let content = "tun:\n  enable: false\n  dns-hijack: \"any:53\"\n";
        let updated = update_tun_in_yaml(content, true).expect("YAML update should succeed");

        let hijack = extract_dns_hijack(&updated).expect("should have dns-hijack");
        assert!(hijack.contains(&"any:53".to_owned()));
        assert!(hijack.contains(&"tcp://any:53".to_owned()));
    }

    #[test]
    fn test_update_tun_disable_no_dns_hijack_added() {
        // Case: enable=false should NOT add dns-hijack
        let content = "tun:\n  enable: true\n";
        let updated = update_tun_in_yaml(content, false).expect("YAML update should succeed");

        // dns-hijack should not be present when disabling
        let yaml = serde_yaml::from_str::<YamlValue>(&updated).expect("valid yaml");
        let tun = yaml
            .as_mapping()
            .and_then(|m| m.get(YamlValue::String("tun".to_owned())))
            .and_then(YamlValue::as_mapping)
            .expect("should have tun mapping");
        assert!(tun
            .get(YamlValue::String("dns-hijack".to_owned()))
            .is_none());
        assert_eq!(
            tun.get(YamlValue::String("enable".to_owned()))
                .and_then(YamlValue::as_bool),
            Some(false)
        );
    }

    #[test]
    fn test_ensure_dns_hijack_entries_directly() {
        // Direct test of ensure_dns_hijack_entries
        let mut tun_map = serde_yaml::Mapping::new();
        ensure_dns_hijack_entries(&mut tun_map);

        let hijack = tun_map
            .get(YamlValue::String("dns-hijack".to_owned()))
            .and_then(YamlValue::as_sequence)
            .expect("should have dns-hijack sequence");
        let values: Vec<String> = hijack
            .iter()
            .map(|v| v.as_str().expect("should be string").to_owned())
            .collect();
        assert!(values.contains(&"any:53".to_owned()));
        assert!(values.contains(&"tcp://any:53".to_owned()));
    }
}

/// Inability to inspect the receipt must block a destructive operation. Only
/// affirmative evidence may be used for readiness or adoption.
#[cfg(target_os = "macos")]
pub(crate) fn has_managed_root_mihomo(managed_exe_path: Option<&std::path::Path>) -> bool {
    managed_exe_path.is_some_and(|exe| !matches!(macos_root::recorded(exe), Ok(None)))
}

#[cfg(target_os = "macos")]
pub(crate) fn has_confirmed_root_mihomo(managed_exe_path: Option<&std::path::Path>) -> bool {
    managed_exe_path.is_some_and(|exe| matches!(macos_root::recorded(exe), Ok(Some(_))))
}

#[cfg(not(target_os = "macos"))]
#[allow(dead_code)]
pub(crate) const fn has_confirmed_root_mihomo(_managed_exe_path: Option<&std::path::Path>) -> bool {
    false
}

#[cfg(not(target_os = "macos"))]
#[allow(dead_code)]
pub(crate) const fn has_managed_root_mihomo(_managed_exe_path: Option<&std::path::Path>) -> bool {
    false
}

/// Run an AppleScript privileged shell command, waiting up to 30s for
/// administrator authorization.
#[cfg(target_os = "macos")]
fn run_privileged_shell_script(script: &str) -> Result<(), String> {
    let mut child = std::process::Command::new("/usr/bin/osascript")
        .args(["-e", script])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|e| format!("Failed to spawn osascript: {e}"))?;

    let timeout = std::time::Duration::from_secs(30);
    let start = std::time::Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if !status.success() {
                    return Err(format!("osascript exit code: {status}"));
                }
                return Ok(());
            }
            Ok(None) => {
                if start.elapsed() >= timeout {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(
                        "osascript timed out waiting for administrator privileges".to_owned()
                    );
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("Failed waiting for osascript: {e}"));
            }
        }
    }
}

/// Shell-escape a value for the single-quoted context inside the privileged
/// `do shell script` strings (same two-phase escaping as the restart script).
///
/// Pure string manipulation, so it is compiled (and unit-tested) on every
/// platform; the privileged scripts themselves are macOS-only.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn shell_escape_single(value: &str) -> String {
    value
        .replace('\'', "'\\''")
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
}

/// Compose the two-layer shell/AppleScript command only from a host-built
/// specification. Never splice arbitrary caller flags into a root command.
#[cfg(any(test, target_os = "macos"))]
pub(crate) fn privileged_script(
    kill_prefix: &str,
    paths: &zephyr_kernel::KernelPaths,
    uid: u32,
    helper: &std::path::Path,
) -> Result<String, String> {
    let wrapper = record_and_exec(uid, helper)?;
    let spec = zephyr_kernel::Kernel::default()
        .launch(paths, zephyr_kernel::LaunchMode::Privileged, &[])
        .map_err(|error| error.to_string())?;
    let text = |path: &std::ffi::OsStr| {
        path.to_str()
            .map(shell_escape_single)
            .ok_or_else(|| "Invalid privileged launch path".to_owned())
    };
    let escaped_config_dir = text(
        spec.cwd
            .as_deref()
            .ok_or("Missing kernel home")?
            .as_os_str(),
    )?;
    let escaped_core_path = text(spec.program.as_os_str())?;
    let log = receipt::log_path(uid);
    let binary = supervisor_path(uid, helper)?;
    let mut args = Vec::with_capacity(spec.args.len());
    for arg in &spec.args {
        // These literal switches were historically unquoted. All values
        // always pass through both escaping layers, including paths.
        let value = text(arg)?;
        args.push(match value.as_str() {
            "-d" | "-f" => value,
            _ => format!("'{value}'"),
        });
    }
    let arguments = args.join(" ");
    let script = format!(
        // nosemgrep: rust-osascript-privilege-escalation — paths are shell-escaped via replace("'", "'\\''")
        // nosemgrep: rust-osascript-command-pattern — escaped values prevent injection
        // The log is recreated inside a root-controlled directory. Only the
        // unprivileged classifier can append. If it exits early, keep draining.
        r#"do shell script "{kill_prefix}sleep 0.3; (umask 077; /bin/rm -f '{log}' && : > '{log}' && /usr/sbin/chown {uid} '{log}') 2>/dev/null; cd '{escaped_config_dir}' && {wrapper} '{escaped_core_path}' {arguments} </dev/null 2>&1 | ( /usr/bin/sudo -n -u '#{uid}' -- '{binary}' --kernel-filter-output; /bin/cat ) >/dev/null 2>&1 &" with administrator privileges"#,
    );

    Ok(script)
}

/// The elevated shell drops to the GUI user's uid before invoking the read-only
/// timestamp probe. Its output is always data, never evaluated as a command.
#[cfg(any(test, target_os = "macos"))]
fn supervisor_path(uid: u32, helper: &std::path::Path) -> Result<String, String> {
    if uid == 0 || !helper.to_str().is_some_and(|path| path.starts_with('/')) {
        return Err("Missing unprivileged kernel supervisor".to_owned());
    }
    Ok(shell_escape_single(
        helper.to_str().ok_or("Invalid supervisor path")?,
    ))
}

/// Capture the native start time in a dedicated shell before exec. The kernel
/// inherits that shell's PID and birth time. The root-owned record is replaced
/// atomically and does not authorize a signal by itself.
#[cfg(any(test, target_os = "macos"))]
fn record_and_exec(uid: u32, helper: &std::path::Path) -> Result<String, String> {
    let record = receipt::receipt_path(uid);
    let binary = supervisor_path(uid, helper)?;
    // The script is constant. Pass values as positional parameters across
    // both the AppleScript and shell quoting boundaries.
    let script = shell_escape_single(concat!(
        "set -eu; record=$1; ",
        "birth=$(/usr/bin/sudo -n -u \"$2\" -- \"$3\" --kernel-process-time $$); shift 3; ",
        "case $birth in ''|0|*[!0-9]*) exit 1;; esac; ",
        "tmp=$(/usr/bin/mktemp \"$record.XXXXXXXX\"); ",
        "trap '/bin/rm -f \"$tmp\"' EXIT; ",
        "printf '%s %s\\n' $$ \"$birth\" > \"$tmp\"; ",
        "/bin/chmod 0644 \"$tmp\"; /bin/mv -f \"$tmp\" \"$record\"; ",
        "exec \"$@\"",
    ));
    Ok(format!(
        "/bin/sh -c '{script}' zephyr-launch '{record}' '#{uid}' '{binary}'"
    ))
}

/// Only a retained child handle or the verified root launch record can supply
/// a target. Recheck the image, cwd and exact creation time after authorization.
#[cfg(any(test, target_os = "macos"))]
fn stop_command(
    target: OwnedPid,
    exe: &std::path::Path,
    uid: u32,
    helper: &std::path::Path,
) -> Result<String, String> {
    let pid = target.pid;
    if pid <= 1 || i32::try_from(pid).is_err() || target.started_at == 0 {
        return Err("Invalid kernel process identity".to_owned());
    }
    let started = target.started_at;
    let binary = supervisor_path(uid, helper)?;
    let home = exe
        .parent()
        .and_then(std::path::Path::to_str)
        .ok_or("Invalid kernel home")?;
    let directory = shell_escape_single(home);
    let image = shell_escape_single(exe.to_str().ok_or("Invalid kernel executable")?);
    // Let the kernel release its TUN device. A tracked child can remain a
    // zombie until its parent reaps it; it no longer holds any descriptors.
    // A timeout blocks replacement without signalling the PID a second time.
    Ok(format!(
        r#"if kill -0 {pid} 2>/dev/null; then [ \"$(/bin/ps -ww -p {pid} -o comm=)\" = '{image}' ] && [ \"$(/usr/sbin/lsof -a -p {pid} -d cwd -Fn 2>/dev/null | /usr/bin/sed -n 's/^n//p')\" = '{directory}' ] && [ \"$(/usr/bin/sudo -n -u '#{uid}' -- '{binary}' --kernel-process-time {pid})\" = '{started}' ] && kill -TERM {pid} || exit 1; n=0; while kill -0 {pid} 2>/dev/null; do case \"$(/bin/ps -p {pid} -o stat=)\" in Z*) break;; esac; [ $n -lt 50 ] || exit 1; /bin/sleep 0.1; n=$((n+1)); done; fi; "#
    ))
}

#[cfg(target_os = "macos")]
pub fn kill_managed_root_mihomo_as_root(
    managed_exe_path: Option<&std::path::Path>,
) -> Result<(), String> {
    let Some(exe) = managed_exe_path else {
        return Ok(());
    };
    let Some(owned) = macos_root::recorded(exe)? else {
        return Ok(());
    };
    stop_owned_root(exe, owned)
}

/// Late startup failures can only clean up the launch they actually saw.
/// A replacement may now own the same executable and controller port.
#[cfg(target_os = "macos")]
pub(super) fn stop_failed_launch(
    exe: &std::path::Path,
    expected: Option<OwnedPid>,
) -> Result<(), String> {
    if let Some(observed) = macos_root::recorded(exe)? {
        if !receipt::confirms(expected, Some(observed)) {
            return Err("Privileged launch changed during cleanup".to_owned());
        }
        stop_owned_root(exe, observed)?;
    }
    wait_for_confirmed_root_exit(Some(exe))
}

#[cfg(target_os = "macos")]
fn stop_owned_root(exe: &std::path::Path, owned: OwnedPid) -> Result<(), String> {
    let helper = std::env::current_exe().map_err(|error| error.to_string())?;
    let body = stop_command(owned, exe, macos_root::uid(), &helper)?;
    run_privileged_shell_script(&stop_script(&body))
}

/// The host installed no routes. A process receipt never authorizes deleting
/// system routes, even if the profile requested automatic routing.
#[cfg(any(test, target_os = "macos"))]
fn stop_script(body: &str) -> String {
    format!(r#"do shell script "{body}" with administrator privileges"#)
}

#[cfg(not(target_os = "macos"))]
pub const fn kill_managed_root_mihomo_as_root(
    _managed_exe_path: Option<&std::path::Path>,
) -> Result<(), String> {
    Ok(())
}

/// Longest wait for a terminated managed root core to disappear before the
/// termination is reported as failed.
#[cfg(target_os = "macos")]
const ROOT_KILL_VERIFY_TIMEOUT_MS: u32 = 8000;

/// Terminate this app's managed root core and confirm that it is gone.
///
/// A successful shell command alone cannot establish that the kernel exited.
#[cfg(target_os = "macos")]
pub fn kill_managed_root_mihomo_as_root_verified(
    managed_exe_path: Option<&std::path::Path>,
) -> Result<(), String> {
    kill_managed_root_mihomo_as_root(managed_exe_path)?;
    wait_for_confirmed_root_exit(managed_exe_path)
}

/// Wait until no executable-confirmed managed root core remains, or fail after
/// [`ROOT_KILL_VERIFY_TIMEOUT_MS`]. Blocking.
#[cfg(target_os = "macos")]
fn wait_for_confirmed_root_exit(managed_exe_path: Option<&std::path::Path>) -> Result<(), String> {
    let mut waited = 0;
    while has_managed_root_mihomo(managed_exe_path) {
        if waited > ROOT_KILL_VERIFY_TIMEOUT_MS {
            return Err("Root mihomo still running after termination".to_owned());
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
        waited += 200;
    }
    Ok(())
}

#[cfg(not(target_os = "macos"))]
pub const fn kill_managed_root_mihomo_as_root_verified(
    _managed_exe_path: Option<&std::path::Path>,
) -> Result<(), String> {
    Ok(())
}

/// Tauri command to terminate this app's managed core with root privileges.
///
/// Scoped to app-owned processes: an unrelated root mihomo service must never
/// be killed.
#[tauri::command]
#[allow(clippy::needless_pass_by_value)]
pub async fn kill_all_mihomo_as_root_cmd(app: tauri::AppHandle) -> Result<(), String> {
    let exe = super::core_process::managed_core_exe_path(&app);
    // Async + `spawn_blocking`: a synchronous command runs on the main thread,
    // and the privileged script waits for the administrator dialog (up to 30s),
    // which would freeze the window for that whole time. The verified variant
    // also confirms the core is actually gone instead of merely assuming it.
    tokio::task::spawn_blocking(move || kill_managed_root_mihomo_as_root_verified(exe.as_deref()))
        .await
        .map_err(|e| e.to_string())?
}

/// Tauri command to disable TUN mode (clears flag and kills root mihomo)
/// Only available on macOS - TUN requires root on macOS
#[tauri::command]
#[cfg(target_os = "macos")]
pub async fn disable_tun_cmd(app: tauri::AppHandle) -> Result<bool, String> {
    require_inline_tun()?;
    // Keep replacement starts excluded until the verified teardown and its
    // TUN-off preference commit both finish.
    let _start_guard =
        super::wait_for_start_lock(&super::CORE_START_LOCK, super::StartLockWait::Bounded)
            .await
            .ok_or_else(|| super::CORE_ALREADY_STARTING.to_owned())?;
    let diagnostics = crate::speed_test::ReloadGuard::acquire();
    let core_instance = {
        let state = app.state::<super::CoreState>();
        let core = crate::backend_event::lock_best_effort(&state.0);
        core.started_at()
    };
    // A cancelled authorization must leave the active TUN state intact.
    let managed_exe = super::core_process::managed_core_exe_path(&app);
    tokio::task::spawn_blocking(move || {
        kill_managed_root_mihomo_as_root(managed_exe.as_deref())?;
        wait_for_confirmed_root_exit(managed_exe.as_deref())
    })
    .await
    .map_err(|e| e.to_string())??;

    {
        let state = app.state::<super::CoreState>();
        let mut core = crate::backend_event::lock_best_effort(&state.0);
        // A replacement may have been published after the root-exit check.
        // Its confirmed diagnostic route belongs to that newer core.
        if core.started_at() == core_instance && core.process().is_none() {
            // Retire admission identity too, so a probe started before the
            // verified kill cannot republish this core's diagnostic state.
            core.set_last_port(None);
            core.set_started_at(None);
        }
    }
    drop(diagnostics);
    crate::speed_test::notify_reloaded(&app);
    set_tun_mode(false);
    // Only the preference is recorded: the frontend restarts the core next, and
    // every start regenerates `run_config.yaml` from it. Nothing after the kill
    // may fail the command: the frontend reads an error as a cancelled disable,
    // which would leave no core while the UI showed TUN on. A failed preference
    // write is returned as `false` so the UI can warn about it instead.
    Ok(record_tun_disabled(&app))
}

/// Legacy config-only disable. Windows uses a checked device handoff instead.
#[tauri::command]
#[cfg(not(target_os = "macos"))]
#[allow(clippy::needless_pass_by_value)]
pub async fn disable_tun_cmd(app: tauri::AppHandle) -> Result<(), String> {
    tokio::task::spawn_blocking(move || set_tun_enabled_internal(&app, false))
        .await
        .map_err(|error| format!("TUN config task failed: {error}"))??;
    set_tun_mode(false);
    Ok(())
}

/// Persist the `tun_enabled` preference in `settings.json` (never touches
/// `run_config.yaml`), so the next launch reads a value that matches what is
/// actually running.
///
/// Persists and publishes while holding the settings lock, the same order
/// `save_settings` / `patch_settings` use: a concurrent writer cannot land in
/// between, and a failed write leaves memory unchanged.
pub fn sync_tun_settings(app: &AppHandle, enable: bool) -> Result<(), String> {
    crate::commit_settings(app, |s| s.tun_enabled = Some(enable))?;
    // The preference a TUN flow just recorded is the state the core
    // is in (or is about to be restarted into) on the user's own
    // behalf, so a live override an override script left behind must
    // not shadow it.
    clear_live_tun_override();
    Ok(())
}

/// Record TUN as off after the root core is already gone.
///
/// Used where TUN has *already* stopped (a verified disable, a failed TUN
/// start), so a failed `settings.json` write cannot be reported as "TUN still
/// on". The in-memory preference is set to `false` even then, so the restart
/// that follows in this session takes the non-TUN path instead of prompting for
/// administrator rights again; the failed write is surfaced as a warning.
///
/// Returns whether the preference reached `settings.json`.
#[must_use]
pub fn record_tun_disabled(app: &AppHandle) -> bool {
    let Err(err) = sync_tun_settings(app, false) else {
        return true;
    };
    let state = app.state::<crate::SettingsState>();
    let mut guard = state
        .0
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    guard.tun_enabled = Some(false);
    drop(guard);
    // The in-memory preference above is now the recorded state, so a live
    // override from an override script must not shadow it either.
    clear_live_tun_override();
    crate::emit_warn!(
        Config,
        CONFIG_PERSIST_FAILED,
        "TUN is off, but saving that to settings failed: {err}"
    );
    false
}

/// Record TUN as on after the core is already running it.
///
/// Mirror of [`record_tun_disabled`] for the on direction, used where
/// TUN has *already* started, so a failed `settings.json` write cannot
/// be reported as "TUN still off". The in-memory preference is set to
/// `true` even then: the tray status reads that memory, and a stale
/// `false` there would keep showing the non-TUN icon for a core that
/// is running TUN. The failed write is surfaced as a warning.
///
/// Returns whether the preference reached `settings.json`.
#[must_use]
pub fn record_tun_started(app: &AppHandle) -> bool {
    let Err(err) = sync_tun_settings(app, true) else {
        return true;
    };
    let state = app.state::<crate::SettingsState>();
    let mut guard = state
        .0
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    guard.tun_enabled = Some(true);
    drop(guard);
    // The in-memory preference above is now the recorded state, so a live
    // override from an override script must not shadow it either.
    clear_live_tun_override();
    crate::emit_warn!(
        Config,
        CONFIG_PERSIST_FAILED,
        "TUN is on, but saving that to settings failed: {err}"
    );
    false
}

fn require_confirmed_tun_runtime(core: &super::CoreData) -> Result<(), String> {
    if core.runtime_reload_unconfirmed() {
        return Err(
            "TUN_UPDATE_UNCONFIRMED: an earlier configuration reload may still apply; restart the core first"
                .to_owned(),
        );
    }
    Ok(())
}

fn require_current_tun_record(
    core: &super::CoreData,
    expected_instance: Option<u64>,
    enable: bool,
) -> Result<(), String> {
    if expected_instance != Some(core.instance_revision()) || (enable && core.last_port().is_none())
    {
        return Err(TUN_RETIRED.to_owned());
    }
    require_confirmed_tun_runtime(core)
}

fn record_tun_in_yaml(source: &str, enable: bool) -> Result<String, String> {
    let mut document: serde_yaml::Value =
        serde_yaml::from_str(source).map_err(|error| error.to_string())?;
    let mapping = document
        .as_mapping_mut()
        .ok_or("Runtime config must be a mapping")?;
    let mut tun = zephyr_core::config::sanitizer::merged_mapping_get(mapping, "tun", 0)
        .cloned()
        .unwrap_or_else(|| serde_yaml::Value::Mapping(serde_yaml::Mapping::new()));
    let fields = tun
        .as_mapping_mut()
        .ok_or("Runtime TUN must be a mapping")?;
    zephyr_core::config::sanitizer::remove_keys_resolved(fields, &["enable"]);
    fields.insert(
        serde_yaml::Value::String("enable".to_owned()),
        serde_yaml::Value::Bool(enable),
    );
    mapping.insert(serde_yaml::Value::String("tun".to_owned()), tun);
    serde_yaml::to_string(&document).map_err(|error| error.to_string())
}

/// Update TUN enable setting in `run_config.yaml` (without restarting core)
pub fn set_tun_enabled_internal(app: &AppHandle, enable: bool) -> Result<(), String> {
    require_inline_tun()?;
    let _config = crate::config_manager::lock_run_config_within(Duration::from_secs(5))
        .map_err(|error| tun_config_lock_error(&error))?;
    let stop_epoch = super::core_process::user_stop_count();
    {
        let state = app.state::<super::CoreState>();
        let core = crate::backend_event::lock_best_effort(&state.0);
        require_confirmed_tun_runtime(&core)?;
        if core.extension_session().is_some() {
            return Err(TUN_RETIRED.to_owned());
        }
    }
    if crate::prism::pipeline::core_start_in_progress() {
        return Err(
            "TUN config update refused during a core start or configuration reload".to_owned(),
        );
    }
    let paths = resolve_app_paths(app)?;
    let config_file = paths.core_dir.join("run_config.yaml");

    if !config_file.exists() {
        return Err("Config file not found".to_owned());
    }

    let content =
        std::fs::read_to_string(&config_file).map_err(|e| format!("Failed to read config: {e}"))?;

    let updated = update_tun_in_yaml(&content, enable)?;

    #[cfg(target_os = "linux")]
    crate::kernel::guard::ensure(app, enable)?;

    write_tun_config_unless_stopped(&config_file, &updated, stop_epoch)
        .map_err(|e| format!("Failed to write config: {e}"))?;

    if let Err(e) = sync_tun_settings(app, enable) {
        // Settings persistence failed after the YAML was already updated.
        // Roll the YAML back so the two files cannot disagree; if the rollback
        // itself fails, surface the original error (the next start reconciles
        // from the authoritative settings).
        let _ = write_tun_config_unless_stopped(&config_file, &content, stop_epoch);
        return Err(e);
    }

    Ok(())
}

fn write_tun_config_unless_stopped(
    path: &std::path::Path,
    content: &str,
    stop_epoch: u64,
) -> Result<(), String> {
    write_tun_config_tracking_candidate(path, content, stop_epoch, None)
}

fn write_tun_config_tracking_candidate(
    path: &std::path::Path,
    content: &str,
    stop_epoch: u64,
    staged_candidate: Option<&std::sync::Mutex<Vec<u8>>>,
) -> Result<(), String> {
    let _cleanup = super::core_process::RUN_CONFIG_CLEANUP_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if super::core_process::user_stopped_since(stop_epoch) {
        return Err("TUN config write cancelled because the core was stopped".to_owned());
    }
    write_file_secure(path, content)?;
    if let Some(candidate) = staged_candidate {
        *candidate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = content.as_bytes().to_vec();
    }
    Ok(())
}

/// Tauri command to set TUN enabled in config (without restarting)
#[tauri::command]
#[allow(clippy::needless_pass_by_value)]
pub async fn set_tun_enabled(app: tauri::AppHandle, enable: bool) -> Result<(), String> {
    tokio::task::spawn_blocking(move || set_tun_enabled_internal(&app, enable))
        .await
        .map_err(|error| format!("TUN config task failed: {error}"))?
}

// Called on write_bundled's blocking worker under the run-config cleanup lock.
fn save_runtime_tun(core_dir: &std::path::Path, enable: bool) -> Result<(), String> {
    let path = core_dir.join("run_config.yaml");
    let source = std::fs::read_to_string(&path).map_err(|error| error.to_string())?;
    let updated = record_tun_in_yaml(&source, enable)?;
    super::secure_io::write_file_secure_atomic(&path, &updated)
}

/// Live changes require the same confirmed delivery as the original PATCH.
/// Only a stopped startup retry can restore a preference without a run.
#[tauri::command]
pub(crate) async fn record_tun_enabled(
    app: AppHandle,
    window: tauri::WebviewWindow,
    enable: bool,
    already_applied: bool,
    expected_instance: Option<u64>,
    run: Option<crate::kernel::commands::ExpectedRun>,
) -> Result<(), String> {
    use crate::kernel::commands;
    const UNKNOWN: &str = "TUN_RECORD_UNCONFIRMED: controller state unavailable";
    if let Some(expected) = run {
        if !already_applied {
            return Err(TUN_RETIRED.to_owned());
        }
        return commands::write_bundled(app, window, expected, UNKNOWN, move |host, writer| {
            require_inline_tun()?;
            let state = host.state::<super::CoreState>();
            let run = {
                let core = crate::backend_event::lock_best_effort(&state.0);
                require_current_tun_record(&core, expected_instance, enable)?;
                core.run_ref().ok_or(TUN_RETIRED)?
            };
            let observed = acknowledged_tun(&state, run, || read_runtime_tun(writer));
            schedule_tun_refresh(host);
            let actual = observed?.ok_or(UNKNOWN)?;
            let _cleanup = super::core_process::RUN_CONFIG_CLEANUP_LOCK
                .lock()
                .map_err(|_lock| UNKNOWN)?;
            if !writer.current() {
                return Err(TUN_RETIRED.to_owned());
            }
            let core = crate::backend_event::lock_best_effort(&state.0);
            require_current_tun_record(&core, expected_instance, enable)?;
            if core.last_port().is_none() || core.run_ref() != Some(run) {
                return Err(TUN_RETIRED.to_owned());
            }
            if actual != enable {
                return Err(UNKNOWN.to_owned());
            }
            let runtime_saved =
                resolve_app_paths(host).and_then(|paths| save_runtime_tun(&paths.core_dir, enable));
            if runtime_saved.is_ok() {
                crate::prism::host::invalidate_rule_insert_cache();
            }
            let saved = if enable {
                record_tun_started(host)
            } else {
                record_tun_disabled(host)
            };
            drop(core);
            if runtime_saved.is_err() || !saved {
                return Err("TUN_RECORD_APPLIED: saving the confirmed preference failed".to_owned());
            }
            Ok(())
        })
        .await
        .map_err(|error| {
            if error.starts_with("TUN_") {
                error
            } else if error == commands::STALE_WRITE {
                TUN_RETIRED.to_owned()
            } else {
                UNKNOWN.to_owned()
            }
        });
    }
    require_inline_tun()?;
    let start = super::CORE_START_LOCK
        .try_lock()
        .map_err(|_busy| TUN_RETIRED)?;
    tokio::task::spawn_blocking(move || {
        let _start = start;
        let _config = crate::config_manager::lock_run_config_within(Duration::from_secs(5))
            .map_err(|error| tun_config_lock_error(&error))?;
        let state = app.state::<super::CoreState>();
        let core = crate::backend_event::lock_best_effort(&state.0);
        if core.started_at().is_some()
            || core.last_port().is_some()
            || core.process().is_some()
            || core.extension_session().is_some()
            || crate::prism::pipeline::core_start_in_progress()
        {
            return Err(TUN_RETIRED.to_owned());
        }
        if already_applied {
            require_current_tun_record(&core, expected_instance, enable)?;
            if !record_tun_disabled(&app) {
                return Err("TUN_RECORD_APPLIED: saving the disabled preference failed".to_owned());
            }
        } else {
            sync_tun_settings(&app, enable)?;
        }
        drop(core);
        Ok(())
    })
    .await
    .map_err(|_join| UNKNOWN.to_owned())?
}

fn reported_tun_value(bytes: &[u8]) -> Option<bool> {
    zephyr_kernel::ClashDialect::Mihomo.config_tun_enabled(&serde_json::from_slice(bytes).ok()?)
}

/// Reconcile the live TUN state with the `tun.enable` the running core
/// has confirmed it applied.
///
/// Override scripts and patch batches rewrite the running config and
/// hot-reload the core without going through the TUN commands, so the
/// saved preference can disagree with the core that is actually
/// running — and tray status trusts the recorded state over the file.
/// When the two disagree, the confirmed state is recorded as the live
/// override (see [`live_tun_override`]), which tray status reads ahead
/// of the preference.
///
/// The saved preference itself is deliberately never written here: the
/// override's effect belongs to the running core alone, so the next
/// core start — which writes the preference into `run_config.yaml` —
/// must still apply the user's own choice once the script is disabled
/// or removed. With nothing recorded yet the tray falls back to the
/// file itself, which already says the right thing, so there is
/// nothing to reconcile in that case either.
///
/// `applied` must be the value the core itself reported after the
/// reload (see `trigger_hot_reload_and_reconcile_tun` in the Prism
/// pipeline): the value written into `run_config.yaml` alone is never
/// enough, because a reload the core refused would otherwise change
/// what the tray reports for a core that never applied it — the same
/// reason the TUN toggle flows record only after the core confirms.
/// On macOS an enabled value is only recorded when a root TUN core is
/// running: a non-root core cannot apply TUN, so its reported value is
/// not a state the tray may show.
///
/// Best-effort, and guarded against racing a TUN toggle: a toggle in
/// progress owns the record, and the state is only recorded while
/// `run_config.yaml` still carries the confirmed value — a newer write
/// (a toggle, a later override) supersedes this reconciliation, and its
/// own flow records the outcome instead. The recording step re-checks
/// both guards while holding the settings lock (see
/// `record_tun_reconciled`), so a toggle that records between the
/// checks above and the write below is never overwritten by this
/// older result.
///
/// `epoch` is the live-state generation the caller snapshot before it
/// reloaded and asked the core (see [`live_tun_state_epoch`]): a
/// preference record or a newer confirmed state landing while the core
/// was being asked bumps the generation and voids this older result,
/// including when the recorded preference value itself did not change.
///
/// Returns whether the reconciliation changed the live state. The
/// caller then repaints the tray (icon refresh and, in lightweight
/// mode, the menu rebuild) itself: tray writes run on the main thread
/// and wait for it, so they must never run while the caller still
/// holds the reload-and-reconcile sequence lock — a main-thread caller
/// waiting on that lock would deadlock against the repaint (see the
/// tray icon claim record in `tray.rs`).
#[must_use]
pub fn reconcile_tun_with_core(app: &AppHandle, applied: bool, epoch: u64) -> bool {
    if is_tun_toggling() || live_tun_state_epoch() != epoch {
        return false;
    }
    #[cfg(target_os = "macos")]
    if applied && !is_tun_mode() {
        return false;
    }
    let Ok(paths) = resolve_app_paths(app) else {
        return false;
    };
    let Ok(content) = std::fs::read_to_string(paths.core_dir.join("run_config.yaml")) else {
        return false;
    };
    if extract_tun_enabled_from_yaml(&content) != applied {
        return false;
    }
    let recorded = {
        let state = app.state::<crate::SettingsState>();
        let guard = state
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.tun_enabled == Some(applied) {
            // The saved preference already describes the running core, so
            // no live override is needed; drop one an earlier reload
            // recorded before the preference caught up with the core. The
            // drop is a compare-and-clear under the live record's own
            // lock, so a stale reconciliation cannot drop a newer
            // override published after its generation snapshot — by a
            // writer holding the settings lock or by one that never
            // takes it — nor lose its own drop to one.
            let dropped = drop_live_tun_override_if_current(epoch);
            drop(guard);
            return dropped;
        }
        guard.tun_enabled
    };
    recorded.is_some() && record_tun_reconciled(app, applied, recorded, epoch)
}

/// Repaint the tray after [`reconcile_tun_with_core`] changed the live
/// state: the icon is backend-owned in lightweight mode, where no
/// frontend sync runs to repaint it. The full menu keeps its submenus
/// and only updates the TUN item. Call this only after the
/// reload-and-reconcile sequence lock has been released (see
/// [`reconcile_tun_with_core`]).
pub fn refresh_tray_after_reconcile(app: &AppHandle) {
    crate::tray::refresh_tray_icon(app);
    crate::tray::rebuild_tray_menu_from_state_if_lightweight(app);
}

/// Record `applied` as the live TUN override, atomically against the
/// snapshot `recorded` that the reconciliation read earlier.
///
/// The whole check-and-set runs under the settings lock — the same
/// lock every preference writer records under (see `commit_settings`)
/// — and the override only lands when the recorded preference is still
/// that snapshot, no toggle has claimed the record in the meantime,
/// and `run_config.yaml` still carries the confirmed value. A toggle
/// that recorded a newer value after the snapshot therefore keeps it:
/// its own recording also clears the live override, and this stale
/// reconciliation must not bring the older value back. The settings
/// themselves are never touched: the override is memory-only, so it
/// ends with this core and with this session.
fn record_tun_reconciled(
    app: &AppHandle,
    applied: bool,
    recorded: Option<bool>,
    epoch: u64,
) -> bool {
    let state = app.state::<crate::SettingsState>();
    let guard = state
        .0
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if guard.tun_enabled != recorded || is_tun_toggling() || live_tun_state_epoch() != epoch {
        return false;
    }
    let Ok(paths) = resolve_app_paths(app) else {
        return false;
    };
    let Ok(content) = std::fs::read_to_string(paths.core_dir.join("run_config.yaml")) else {
        return false;
    };
    if extract_tun_enabled_from_yaml(&content) != applied {
        return false;
    }
    // Publish while the settings guard is still held, and as one
    // compare-and-set under the live record's own lock: the generation
    // is rechecked at the write itself, so a drop that landed during
    // the file reads above — from a preference writer after its commit,
    // or from a core stop/start, which never takes the settings lock —
    // voids this older result instead of being overwritten by it. The
    // same critical section also covers the no-change case: a reload
    // that confirms the state the override already holds reports no
    // change, so the caller does not repaint the tray (and, in
    // lightweight mode, rebuild the menu) on every such reload for no
    // reason. A preference record whose drop has not landed yet is
    // unaffected either way: its drop runs after this publish and
    // removes the override, as its own recording requires.
    let published = publish_live_tun_override_if_current(applied, epoch);
    drop(guard);
    published
}

/// Initialize TUN mode flag from config file (call at app startup)
pub fn init_tun_mode_from_config(app: &AppHandle) -> Result<(), String> {
    // Only publication of a verified host can set this flag.
    if cfg!(any(windows, target_os = "macos")) {
        return Ok(());
    }
    let paths = resolve_app_paths(app)?;
    let config_file = paths.core_dir.join("run_config.yaml");

    if !config_file.exists() {
        return Ok(());
    }

    let content =
        std::fs::read_to_string(&config_file).map_err(|e| format!("Failed to read config: {e}"))?;

    let tun_enabled = extract_tun_enabled_from_yaml(&content);

    set_tun_mode(tun_enabled);
    emit_info!(
        System,
        SYS_TUN_FAILED,
        "TUN mode initialized from config: {tun_enabled}"
    );

    Ok(())
}

/// Tauri command to restart mihomo core with root privileges on macOS for TUN mode
/// Only return the published generation to the frontend.
#[tauri::command]
#[cfg(target_os = "macos")]
pub(crate) async fn restart_core_as_root_cmd(
    app: tauri::AppHandle,
    window: tauri::WebviewWindow,
    run: crate::kernel::commands::ExpectedRun,
) -> Result<super::CoreStartResult, String> {
    use crate::kernel::{
        commands, prepared::native::startup, start_intent::STARTS, supervisor::network,
    };
    const STALE: &str = "TUN_RECORD_RETIRED: the running delivery changed";
    require_inline_tun()?;
    let url = window.url().map_err(|_error| STALE)?;
    if !commands::main_document(window.label(), &url) {
        return Err(STALE.to_owned());
    }
    // A stop the user begins while this restart waits for the lock below
    // cancels it: the restart asked for before that stop no longer runs.
    let stops_before = super::core_process::user_stop_begins();
    let stop_epoch = super::core_process::user_stop_count();
    let network_epoch = network::awake_revision().ok_or(STALE)?;
    let state = app.state::<super::CoreState>();
    let current = || -> Result<_, String> {
        startup::require_ordinary(&app)?;
        if super::core_process::user_stopped_since(stop_epoch) || !network::awake_at(network_epoch)
        {
            return Err(STALE.to_owned());
        }
        let core = state.0.lock().map_err(|_lock| STALE)?;
        let expected = run.bundled(&core).ok_or(STALE)?;
        if !core
            .process()
            .is_some_and(|child| child.bundled_current(expected))
        {
            return Err(STALE.to_owned());
        }
        Ok(std::sync::Arc::clone(&core.applied().ok_or(STALE)?.text))
    };
    let (intent, previous) = {
        let _start = super::CORE_START_LOCK.try_lock().map_err(|_busy| STALE)?;
        let previous = current()?;
        (STARTS.begin(false).ok_or(STALE)?, previous)
    };
    let permit = intent.permit().await.ok_or(STALE)?;
    let caller = intent.id();
    let host = app.clone();
    let candidate = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let active = || {
            STARTS.active(&caller)
                && !super::core_process::user_stopped_since(stop_epoch)
                && network::awake_at(network_epoch)
        };
        if !active() {
            return Err(STALE.to_owned());
        }
        let paths = resolve_app_paths(&host)?;
        let exe = get_core_exe_path(&host)?;
        let installed =
            zephyr_kernel_install::recovery::OrdinaryLaunch::capture(&paths.core_dir, &exe)
                .map_err(|_io| STALE)?;
        let checked = super::root_candidate::prepare(previous.delivered(), &generate_secret())?;
        crate::kernel::launch::check_candidate(
            &exe,
            &paths.core_dir,
            &[],
            checked.as_bytes(),
            active,
        )
        .map_err(|_error| "TUN candidate check failed")?;
        Ok(RootDelivery::Toggle {
            previous,
            checked,
            installed,
        })
    })
    .await
    .map_err(|_join| "TUN candidate task failed")??;
    let _start_guard =
        super::wait_for_start_lock(&super::CORE_START_LOCK, super::StartLockWait::Bounded)
            .await
            .ok_or_else(|| super::CORE_ALREADY_STARTING.to_owned())?;
    if !intent.current() {
        return Err(STALE.to_owned());
    }
    let _mode = super::subscription::lock_mode_for_overlay(&app).await?;
    // A stop of the user's still running is cleaning up the core this
    // restart replaces: as a start does, the restart lets it finish first,
    // instead of racing its kill with the authorization script.
    if !super::core_process::wait_for_running_stops().await {
        return Err(super::core_process::CORE_STILL_STOPPING.to_owned());
    }
    if super::core_process::user_stop_begins() != stops_before {
        return Err(super::core_process::CORE_STOPPED_BEFORE_START.to_owned());
    }
    let user_stopped = || super::core_process::user_stop_begins() != stops_before;
    // Adopt from the same runtime file the privileged launch reads. Set the
    // start guard under the writers' lock, then retain it through adoption so
    // a no-reload Prism write cannot replace that file while authorization waits.
    let config_start = tokio::task::spawn_blocking(|| {
        let _config = crate::prism::pipeline::RUN_CONFIG_LOCK
            .lock()
            .map_err(|error| format!("Run config lock poisoned: {error}"))?;
        Ok::<_, String>(crate::prism::pipeline::CoreStartGuard::acquire())
    })
    .await
    .map_err(|error| format!("Start guard task failed: {error}"))??;
    if user_stopped() {
        return Err(super::core_process::CORE_STOPPED_BEFORE_START.to_owned());
    }
    current()?;
    let restarted = restart_core_as_root_with_config(&app, stop_epoch, candidate).await;
    if let Some(error) = restarted.as_ref().err().filter(|error| error.script_ran()) {
        // The helper may have replaced the tracked child before failing.
        // Its old diagnostic route is no longer evidence of a live listener.
        // Recovery/adoption will confirm a surviving or restarted core.
        let mut core = crate::backend_event::lock_best_effort(&state.0);
        core.set_speed_test_listener(None);
        core.set_speed_test_group_owned(None);
        core.set_confirmed_runtime_config(None);
        drop(core);
        drop(config_start);
        crate::speed_test::notify_reloaded(&app);
        return Err(if user_stopped() {
            super::core_process::CORE_STOPPED_MEANWHILE.to_owned()
        } else {
            format!("{}: {}", ROOT_START_FAILED_MARKER, error.message())
        });
    }
    // The user stopped the core while the authorization waited: a failed
    // restart is not recovered (that would start the core they stopped),
    // and a root core it brought up is adopted only to be stopped again.
    if user_stopped() {
        if let Ok((secret, launch_content, owner)) = &restarted {
            adopt_toggled_root_core(&app, secret, launch_content, *owner).await;
            return stop_root_core_after_user_stop(&app).await;
        }
        return Err(super::core_process::CORE_STOPPED_MEANWHILE.to_owned());
    }
    let (secret, launch_content, owner) = restarted.map_err(|e| {
        // Preserve the "script ran" classification across the string boundary.
        // `root_start_failed` is what makes the frontend run its recovery: for
        // these variants the script already killed the user's core, so reporting
        // a plain message would leave a stopped core behind a misleading
        // "Authorization failed". The human-readable detail is kept as a suffix.
        if e.script_ran() {
            format!("{}: {}", ROOT_START_FAILED_MARKER, e.message())
        } else {
            e.to_string()
        }
    })?;
    adopt_toggled_root_core(&app, &secret, &launch_content, owner).await;
    // A stop that ran while the adoption awaited the old child's exit found
    // no root core to stop yet, and the adoption then marked it running:
    // stop it now, as when the stop came during the authorization.
    if user_stopped() {
        return stop_root_core_after_user_stop(&app).await;
    }
    drop(config_start);
    crate::speed_test::notify_reloaded(&app);
    Ok(super::CoreStartResult::published(
        &app.state::<super::CoreState>(),
    ))
}

/// Stop the root core a TUN restart brought up after the user stopped the
/// core meanwhile. Reports the restart (TUN on, core running) only when the
/// stop failed and the core is still tracked; otherwise the stop.
#[cfg(target_os = "macos")]
async fn stop_root_core_after_user_stop(app: &AppHandle) -> Result<super::CoreStartResult, String> {
    let app_for_stop = app.clone();
    let (stop_res, still_tracked) = tokio::task::spawn_blocking(move || {
        let stop_state = app_for_stop.state::<super::CoreState>();
        let res = super::core_process::stop_core_inner(&app_for_stop, &stop_state);
        // A stop can report a cleanup error after it confirmed the
        // core gone: what counts is whether one is left.
        let still_tracked = {
            let lock = stop_state
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            lock.process().is_some() || lock.started_at().is_some()
        };
        (res, still_tracked)
    })
    .await
    .unwrap_or_else(|e| (Err(format!("Failed to stop core: {e}")), true));
    if let Err(e) = &stop_res {
        crate::emit_warn!(
            Core,
            CORE_STOP_FAILED,
            "Failed to stop the root core started while the user stopped it: {e}"
        );
        if still_tracked {
            // The root core still runs: report the restart (TUN on,
            // core running), not a stop that did not happen.
            return Ok(super::CoreStartResult::published(
                &app.state::<super::CoreState>(),
            ));
        }
    }
    Err(super::core_process::CORE_STOPPED_MEANWHILE.to_owned())
}

/// Point `CoreState` at the root core a TUN toggle just started.
///
/// The privileged script killed the tracked unprivileged child and started a
/// root core on `run_config.yaml`. The controller port and proxy endpoint are
/// taken from the launch snapshot rather than kept: a core that crashed before the
/// toggle has had them cleared, and without them status reports the core as
/// stopped, the next non-forced start cannot reuse the root core (and prompts
/// for administrator rights again), and the system proxy has no endpoint.
#[cfg(target_os = "macos")]
async fn adopt_toggled_root_core(
    app: &AppHandle,
    secret: &str,
    launch_content: &str,
    owner: OwnedPid,
) {
    let tracked = {
        let state = app.state::<super::CoreState>();
        let mut guard = crate::backend_event::lock_best_effort(&state.0);
        let child = guard.take_process();
        drop(guard);
        child
    };
    if let Some(child) = tracked {
        let _ = tokio::task::spawn_blocking(move || {
            let _ = super::core_process::terminate_child_process(child);
        })
        .await;
    }
    let listener = crate::speed_test::route_from_config(launch_content);
    let expected = {
        let state = app.state::<super::CoreState>();
        let mut guard = crate::backend_event::lock_best_effort(&state.0);
        guard.set_last_proxy_endpoint(super::core_process::extract_configured_proxy_endpoint(
            launch_content,
        ));
        guard.set_last_port(Some(zephyr_core::process::parse_external_controller_port(
            launch_content.to_owned(),
        )));
        guard.set_last_secret(secret.to_owned());
        guard.set_last_custom_args(None);
        guard.set_last_log_path(Some(get_tun_log_path()));
        guard.set_started_at(Some(std::time::Instant::now()));
        guard.bind_privileged(owner);
        (guard.last_port(), guard.started_at())
    };
    let app_for_listener = app.clone();
    let confirmation_secret = secret.to_owned();
    let _ = tokio::task::spawn_blocking(move || {
        if let Some(port) = expected.0 {
            let _ = crate::speed_test::confirm_listener(
                &app_for_listener,
                listener,
                port,
                &confirmation_secret,
                expected.1,
            );
        }
    })
    .await;
}

/// On non-macOS platforms, this is a no-op
#[tauri::command]
#[cfg(not(target_os = "macos"))]
pub(crate) async fn restart_core_as_root_cmd(
    _app: tauri::AppHandle,
    _window: tauri::WebviewWindow,
    _run: crate::kernel::commands::ExpectedRun,
) -> Result<super::CoreStartResult, String> {
    Err("Privileged restart unavailable".to_owned())
}

/// Grant `CAP_NET_ADMIN` capability to the mihomo binary on Linux and install
/// a `PolicyKit` rule to allow DNS/route configuration without password prompts.
/// Uses pkexec to prompt for authentication once, then runs setcap
/// and installs the polkit rule file.
#[tauri::command]
#[cfg(target_os = "linux")]
pub(crate) async fn grant_linux_tun_permission(
    app: tauri::AppHandle,
    window: tauri::WebviewWindow,
    run: crate::kernel::commands::ExpectedRun,
) -> Result<u64, String> {
    use super::core_process::get_core_exe_path;
    let url = window.url().map_err(|_error| "TUN_RECORD_RETIRED")?;
    if !crate::kernel::commands::main_document(window.label(), &url) {
        return Err("TUN_RECORD_RETIRED".to_owned());
    }
    let stops = super::core_process::permission_target(&app.state::<super::CoreState>(), run)?;
    let core_path = get_core_exe_path(&app)?;
    let core_path_str = core_path
        .to_str()
        .ok_or_else(|| "Core path contains invalid UTF-8".to_owned())?;

    emit_info!(
        System,
        SYS_TUN_FAILED,
        "Granting CAP_NET_ADMIN and installing the TUN policy"
    );

    // `whoami` may spawn a process and pkexec waits for the user to
    // authenticate: run both on the blocking pool, not an async worker.
    let core_path_owned = core_path_str.to_owned();
    let output = tokio::task::spawn_blocking(move || {
        crate::kernel::guard::inspector_ready(true)?;
        let username = whoami().map_err(|e| format!("Failed to get username: {e}"))?;
        run_pkexec_grant(&core_path_owned, &username)
    })
    .await
    .map_err(|e| format!("Failed to execute pkexec: {e}"))??;

    if output.status.success() {
        emit_info!(
            System,
            SYS_TUN_FAILED,
            "CAP_NET_ADMIN granted and polkit rule installed successfully"
        );
        Ok(stops)
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr);
        if stderr.contains("Request dismissed")
            || stderr.contains("canceled")
            || stderr.contains("cancelled")
        {
            Err("canceled".to_owned())
        } else {
            Err("Linux TUN permission grant failed".to_owned())
        }
    }
}

/// Run the pkexec script that grants the capabilities and installs the
/// polkit rule for `username`. Blocks until the user answers the prompt.
#[cfg(target_os = "linux")]
fn run_pkexec_grant(core_path_str: &str, username: &str) -> Result<std::process::Output, String> {
    let polkit_rule = format!(
        r#"polkit.addRule(function(action, subject) {{
    if ((action.id == "org.freedesktop.resolve1.set-domains" ||
         action.id == "org.freedesktop.resolve1.set-default-route" ||
         action.id == "org.freedesktop.resolve1.set-dns-servers" ||
         action.id == "org.freedesktop.resolve1.revert" ||
         action.id == "org.freedesktop.NetworkManager.settings.modify.system" ||
         action.id == "org.freedesktop.NetworkManager.network-control") &&
        subject.user == "{username}") {{
        return polkit.Result.YES;
    }}
}});
"#
    );

    // Combined script: setcap + polkit rule installation
    let script = r#"set -e
export PATH="/usr/sbin:/sbin:$PATH"

# Grant network capabilities to mihomo
setcap cap_net_admin,cap_net_bind_service+ep "$1"

# Install polkit rule for passwordless DNS/route operations
mkdir -p /etc/polkit-1/rules.d
printf '%s' "$2" > /etc/polkit-1/rules.d/50-zephyr-tun.rules
chmod 644 /etc/polkit-1/rules.d/50-zephyr-tun.rules"#;

    std::process::Command::new("pkexec")
        .args(["bash", "-c", script, "bash", core_path_str, &polkit_rule])
        .output()
        .map_err(|e| format!("Failed to execute pkexec: {e}"))
}

#[cfg(target_os = "linux")]
fn whoami() -> Result<String, String> {
    let name = std::env::var("USER")
        .or_else(|_| std::env::var("LOGNAME"))
        .or_else(|_| {
            let output = std::process::Command::new("whoami")
                .output()
                .map_err(|e| format!("Failed to execute whoami: {e}"))?;
            if !output.status.success() {
                let stderr = String::from_utf8_lossy(&output.stderr);
                return Err(format!("whoami failed: {stderr}"));
            }
            Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
        })?;
    if name.is_empty()
        || !name
            .chars()
            .all(|c| c.is_alphanumeric() || c == '_' || c == '-' || c == '.' || c == '@')
    {
        return Err(format!("Invalid username for polkit rule: {name}"));
    }
    Ok(name)
}

/// On non-Linux platforms, this is a no-op
#[tauri::command]
#[cfg(not(target_os = "linux"))]
pub(crate) async fn grant_linux_tun_permission(_app: tauri::AppHandle) -> Result<(), String> {
    Ok(())
}

/// Apply Windows TCP performance optimizations.
/// This is now a no-op — TCP optimizations have been moved to the
/// Network Optimization feature (`network_optim` module) and are no
/// longer auto-applied during TUN mode.
#[tauri::command]
#[cfg(target_os = "windows")]
#[allow(clippy::missing_const_for_fn)]
pub fn apply_windows_tcp_optimizations() -> Result<(), String> {
    // No-op: TCP optimizations moved to network_optim module
    Ok(())
}

/// On non-Windows platforms, this is a no-op
#[tauri::command]
#[cfg(not(target_os = "windows"))]
pub const fn apply_windows_tcp_optimizations() -> Result<(), String> {
    Ok(())
}
