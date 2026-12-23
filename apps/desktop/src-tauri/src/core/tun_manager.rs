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

/// Apply only the live TUN value, serialized with full runtime DNS reloads.
/// The caller confirms it through the controller before recording a preference.
#[tauri::command]
pub async fn apply_runtime_tun(
    app: AppHandle,
    enable: bool,
    expected_instance: Option<u64>,
) -> Result<(), String> {
    tokio::task::spawn_blocking(move || {
        let _config = crate::config_manager::lock_run_config_within(Duration::from_secs(5))
            .map_err(|error| tun_config_lock_error(&error))?;
        if crate::prism::pipeline::core_start_in_progress() {
            return Err("TUN_UPDATE_BUSY: core startup or reload is in progress".to_owned());
        }
        let state = app.state::<super::CoreState>();
        let (port, secret, instance) = {
            let core = crate::backend_event::lock_best_effort(&state.0);
            if expected_instance.is_some_and(|expected| expected != core.instance_revision()) {
                return Err("TUN_RECORD_RETIRED: the observed core is no longer current".to_owned());
            }
            require_confirmed_tun_runtime(&core)?;
            (
                core.last_port().ok_or("Core is stopped")?,
                core.last_secret().to_owned(),
                core.started_at(),
            )
        };
        let client = reqwest::blocking::Client::builder()
            .no_proxy()
            .connect_timeout(Duration::from_secs(1))
            .timeout(Duration::from_secs(5))
            .build()
            .map_err(|error| error.to_string())?;
        crate::kernel::control::ClashApi::new(port, &secret)
            .patch_tun(&client, enable)?
            .send()
            .map_err(|error| {
                if crate::config_manager::reload_may_still_land(&error) {
                    let mut core = crate::backend_event::lock_best_effort(&state.0);
                    let same_instance = core.last_port() == Some(port)
                        && core.last_secret() == secret
                        && core.started_at() == instance;
                    if same_instance {
                        core.mark_runtime_reload_unconfirmed();
                    }
                    drop(core);
                    if same_instance {
                        crate::speed_test::speed_test_cancel(None);
                        crate::speed_test::lookup_exit_ip_cancel();
                        crate::speed_test::notify_reloaded(&app);
                    }
                    format!("TUN_UPDATE_UNCONFIRMED: {}", error.without_url())
                } else {
                    error.without_url().to_string()
                }
            })?
            .error_for_status()
            .map_err(|error| error.without_url().to_string())?;
        let core = crate::backend_event::lock_best_effort(&state.0);
        if core.last_port() != Some(port)
            || core.last_secret() != secret
            || core.started_at() != instance
            || crate::prism::pipeline::core_start_in_progress()
        {
            return Err("TUN_UPDATE_UNCONFIRMED: core changed during TUN update".to_owned());
        }
        drop(core);
        Ok(())
    })
    .await
    .map_err(|error| error.to_string())?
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

#[cfg(target_os = "macos")]
use zephyr_core::config::tun::{extract_secret_from_yaml, set_secret_in_yaml};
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
    "/Library/Logs/Zephyr/tun.log".to_string()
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

/// PIDs of root-owned processes running *this app's* managed core.
///
/// Readiness decisions during a root restart must be scoped to app-owned
/// processes: an unrelated root mihomo service that happens to (re)start or
/// hold the controller port must not make the app's core look started.
#[cfg(target_os = "macos")]
pub(super) async fn get_managed_root_pids_async(core_path: std::path::PathBuf) -> Vec<i32> {
    tokio::task::spawn_blocking(move || managed_root_mihomo_pids(Some(&core_path)))
        .await
        .unwrap_or_default()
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
) -> RootStartError {
    restore_run_config(config_file, original_config, stop_epoch, staged_candidate);
    let mut err = String::new();
    if let Some(mut stderr) = child.stderr.take() {
        let _ = std::io::Read::read_to_string(&mut stderr, &mut err);
    }
    if err.contains("canceled") || err.contains("User canceled") {
        RootStartError::Canceled("canceled".to_owned())
    } else if err.is_empty() {
        RootStartError::ExecutionFailed("osascript failed".to_owned())
    } else {
        RootStartError::ExecutionFailed(format!("osascript failed: {err}"))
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
/// Returns the secret for frontend to update
#[cfg(target_os = "macos")]
pub async fn restart_core_as_root(
    app: &AppHandle,
    enable_tun: bool,
    stop_epoch: u64,
    staged_candidate: std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
) -> Result<String, RootStartError> {
    restart_core_as_root_with_config(app, enable_tun, stop_epoch, Some(staged_candidate))
        .await
        .map(|(secret, _)| secret)
}

#[cfg(target_os = "macos")]
async fn restart_core_as_root_with_config(
    app: &AppHandle,
    enable_tun: bool,
    stop_epoch: u64,
    staged_candidate: Option<std::sync::Arc<std::sync::Mutex<Vec<u8>>>>,
) -> Result<(String, String), RootStartError> {
    let paths = resolve_app_paths(app)?;
    let core_path = get_core_exe_path(app)?;
    ensure_executable(&core_path)?;

    let launch_paths = zephyr_kernel::Kernel::default().paths(&core_path, &paths.core_dir);
    let config_dir_str = paths.core_dir.to_string_lossy();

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

    // Keep the current secret, or generate one when it is missing or empty: an
    // empty secret would let any unauthenticated controller pass the probe.
    let secret = extract_secret_from_yaml(&content)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| generate_secret());

    // Update TUN setting, then the top-level controller secret (nested
    // `secret:` keys in proxy/listener blocks stay untouched).
    let updated = update_tun_in_yaml(&content, enable_tun)
        .and_then(|toggled| set_secret_in_yaml(&toggled, &secret).map_err(|e| e.to_string()))?;

    let staging_path = config_file.clone();
    let staging_content = updated.clone();
    let staging_candidate = staged_candidate.as_ref().map(std::sync::Arc::clone);
    tokio::task::spawn_blocking(move || {
        let _reconcile = crate::prism::pipeline::acquire_reload_reconcile_lock();
        write_tun_config_tracking_candidate(
            &staging_path,
            &staging_content,
            stop_epoch,
            staging_candidate.as_deref(),
        )
    })
    .await
    .map_err(|error| format!("TUN staging task failed: {error}"))?
    .map_err(|error| format!("Failed to write config: {error}"))?;

    // Build the command: kill all mihomo (including root), wait, then start new
    // All in one osascript with administrator privileges
    let log_path = get_tun_log_path();

    // Security: Unlink if log_path is a pre-existing symlink to prevent privilege escalation via root redirection.
    if let Ok(meta) = tokio::fs::symlink_metadata(&log_path).await {
        if meta.file_type().is_symlink() {
            let _ = tokio::fs::remove_file(&log_path).await;
        }
    }

    // CRITICAL: Escape paths in two phases — shell first, then AppleScript
    // 1. Shell-escape: replace ' with '\'' for single-quote context (end quote, escaped quote, start quote)
    // 2. AppleScript-escape: replace \ with \\ and " with \" to prevent breaking the outer "do shell script" literal
    let escaped_config_dir = shell_escape_single(&config_dir_str);

    // Launch the managed core by its ABSOLUTE path (not `./name` after `cd`):
    // `ps comm` then reports the absolute executable path, so managed-process
    // detection can match it exactly instead of relying on the legacy
    // working-directory probe for root-owned processes.
    let core_path_str = core_path.to_string_lossy();
    let escaped_core_path = shell_escape_single(&core_path_str);
    let uid = unsafe { libc::getuid() };
    // Terminate only this app's managed core processes (root- and user-owned):
    // an unrelated root mihomo service must never be killed by a TUN start.
    // The scan runs `ps` twice (plus `lsof` per legacy candidate), so it goes
    // through `spawn_blocking` like every other process probe here.
    let core_path_for_scan = core_path.clone();
    let (confirmed_pids, legacy_pids) = tokio::task::spawn_blocking(move || {
        let confirmed = managed_mihomo_pids_scoped(&core_path_for_scan, false);
        let confirmed_set: std::collections::HashSet<i32> = confirmed.iter().copied().collect();
        let legacy = legacy_candidate_pids()
            .into_iter()
            .filter(|pid| !confirmed_set.contains(pid))
            .collect::<Vec<_>>();
        (confirmed, legacy)
    })
    .await
    .unwrap_or_default();
    // The PIDs were collected before the authorization dialog, so the script
    // re-verifies each one before SIGKILL: confirmed PIDs must still show the
    // managed executable; otherwise (for both loops) the legacy launch identity
    // must still hold — the app's core directory as working directory (`lsof`
    // works here because the script runs as root) plus argv[0] named
    // `mihomo`/`zephyr-mihomo` and the managed `run_config.yaml` argument.
    let (confirmed_cmd, legacy_cmd) = build_pid_kill_commands(
        &confirmed_pids,
        &legacy_pids,
        &escaped_core_path,
        &escaped_config_dir,
    );
    let mut kill_parts: Vec<String> = Vec::new();
    if !confirmed_cmd.is_empty() {
        // nosemgrep: rust-oscript-privilege-escalation — escaped paths + numeric PIDs
        // nosemgrep: rust-oscript-command-pattern — escaped values prevent injection
        kill_parts.push(confirmed_cmd);
    }
    if !legacy_cmd.is_empty() {
        // nosemgrep: rust-oscript-privilege-escalation — escaped paths + numeric PIDs
        // nosemgrep: rust-osascript-command-pattern — escaped values prevent injection
        kill_parts.push(legacy_cmd);
    }
    let kill_prefix = kill_parts.join(" ");
    let script = privileged_script(&kill_prefix, &launch_paths, &log_path, uid)?;

    // Spawn osascript without waiting for it to complete
    // The & at the end of the shell command makes mihomo run in background
    // but osascript might still wait, so we use spawn() instead of output()
    // Snapshot managed root PIDs before the script so only processes this app
    // starts count as "new" (an unrelated root mihomo service must not make the
    // app's core look started).
    let initial_root_pids: Vec<i32> = get_managed_root_pids_async(core_path.clone()).await;
    let spawned = spawn_recorded_root_script(
        std::process::Command::new("osascript")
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
    let mut started = false;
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
                        ));
                    }
                    script_finished = true;
                    // This run re-verified every legacy candidate as root, just
                    // like the standalone kill does. Recording them matters
                    // because this script is not only a kill: a foreign root
                    // core skipped here would otherwise be handed to the kill
                    // script again by any later verified kill — this function's
                    // own failure paths, `disable_tun_cmd`, `stop_core` — and
                    // put a second administrator dialog in front of the user for
                    // a process that would be skipped again anyway.
                    remember_privileged_legacy_checked(&legacy_pids);
                }
                Ok(None) => {
                    // Password dialog is still showing or script is still executing,
                    // but child may already have started mihomo in background.
                }
                Err(_) => {}
            }
        }

        // Authenticated, not a bare TCP connect: the probe has to tell our own core
        // apart from whatever else happens to be listening on `api_port`. An
        // unauthenticated connect is satisfied by any listener, so a core that
        // failed to bind its own API would be reported as a successful start.
        let is_ready = if api_port > 0 {
            super::core_process::authenticated_health_check_once(
                api_port,
                &secret,
                std::time::Duration::from_millis(500),
            )
            .await
        } else {
            true
        };
        let current_root_pids = get_managed_root_pids_async(core_path.clone()).await;
        let new_root_running = current_root_pids
            .iter()
            .any(|pid| !initial_root_pids.contains(pid));
        let ready_now = new_root_running && is_ready;
        if ready_now {
            started = true;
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

    if started {
        // The new core only launches after the kill prefix, so the prefix has
        // already re-verified every legacy candidate as root even when the core
        // answered before `osascript` exited.
        remember_privileged_legacy_checked(&legacy_pids);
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
        let current_root_pids = get_managed_root_pids_async(core_path.clone()).await;
        let new_root_present = current_root_pids
            .iter()
            .any(|pid| !initial_root_pids.contains(pid));

        if new_root_present {
            // New root mihomo started right at the deadline; proceed to verify port
        } else if script_finished {
            let core_path_for_kill = core_path.clone();
            let kill_res = tokio::task::spawn_blocking(move || {
                kill_managed_root_mihomo_as_root_verified(Some(&core_path_for_kill))
            })
            .await;
            if kill_res.ok().and_then(Result::ok).is_some() {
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
            let mut script_actually_ran = false;
            for _ in 0..6 {
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                let late_root_pids = get_managed_root_pids_async(core_path.clone()).await;
                if late_root_pids
                    .iter()
                    .any(|pid| !initial_root_pids.contains(pid))
                {
                    script_actually_ran = true;
                    break;
                }
                if initial_root_pids
                    .iter()
                    .any(|pid| !late_root_pids.contains(pid))
                {
                    // The old root core is gone, so the script's kill ran. The
                    // fresh core may have crashed right after; either way the
                    // previous run config must not be restored.
                    script_actually_ran = true;
                    break;
                }
            }
            if script_actually_ran {
                // The script ran: treat it as the start-timeout path so the
                // caller does not restore the previous run config while a root
                // core with the new config is running.
                let core_path_for_kill = core_path.clone();
                let kill_res = tokio::task::spawn_blocking(move || {
                    kill_managed_root_mihomo_as_root_verified(Some(&core_path_for_kill))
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

    // Wait for port to be bound (or verify root daemon liveness if controller is disabled)
    let mut bound = false;
    if api_port == 0 {
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        bound = get_managed_root_pids_async(core_path.clone())
            .await
            .iter()
            .any(|pid| !initial_root_pids.contains(pid));
    } else {
        // Authenticated for the same reason as the start poll above: a bare
        // connect is satisfied by any listener on `api_port`.
        for _ in 0..10 {
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            if super::core_process::authenticated_health_check_once(
                api_port,
                &secret,
                std::time::Duration::from_millis(500),
            )
            .await
            {
                bound = true;
                break;
            }
        }
    }

    if !bound {
        let core_path_for_kill = core_path.clone();
        let kill_res = tokio::task::spawn_blocking(move || {
            kill_managed_root_mihomo_as_root_verified(Some(&core_path_for_kill))
        })
        .await;
        if kill_res.ok().and_then(Result::ok).is_some() {
            set_tun_mode(false);
        }
        return Err(RootStartError::ScriptRanPortBindTimeout(
            "Root mihomo started but its controller did not answer in time".to_owned(),
        ));
    }

    // Mark TUN mode as active
    set_tun_mode(true);
    // Remember which executable this root core runs, so later cleanup can
    // still identify it if the binary is replaced or removed.
    record_root_core_exe(&core_path);

    Ok((secret, updated))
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
    fn recording_tun_replaces_tagged_enable_keys() {
        let source = "tun: {!custom enable: false, dns-hijack: ['any:53']}\n";
        let updated = record_tun_in_yaml(source, true).unwrap();
        let actual: serde_yaml::Value = serde_yaml::from_str(&updated).unwrap();
        assert_eq!(actual["tun"]["enable"], true);
        assert_eq!(actual["tun"]["dns-hijack"][0], "any:53");
        assert_eq!(actual["tun"].as_mapping().unwrap().len(), 2);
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

    #[test]
    fn saved_tun_pref_reads_only_a_set_preference() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("settings.json");
        assert_eq!(saved_tun_pref(&file), None);
        std::fs::write(&file, r#"{"tun_enabled": true, "mode": "rule"}"#).unwrap();
        assert_eq!(saved_tun_pref(&file), Some(true));
        std::fs::write(&file, r#"{"tun_enabled": false}"#).unwrap();
        assert_eq!(saved_tun_pref(&file), Some(false));
        std::fs::write(&file, r#"{"tun_enabled": null}"#).unwrap();
        assert_eq!(saved_tun_pref(&file), None);
        std::fs::write(&file, "not json").unwrap();
        assert_eq!(saved_tun_pref(&file), None);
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

    /// Shared expectations for both kill loops: the working directory may only
    /// authorise a SIGKILL together with the legacy launch identity (argv[0]
    /// named `mihomo`/`zephyr-mihomo` plus the managed `run_config.yaml`
    /// argument), and every shell-visible quote must be escaped for `AppleScript`.
    fn assert_rechecks_legacy_identity(snippet: &str) {
        assert!(snippet.contains("if [ \\\"$cwd\\\" = '/Applications/Zephyr.app/Contents/MacOS/core' ] && [ \\\"$cfg\\\" = 1 ] && [ \\\"$named\\\" = 1 ]; then ok=1; fi;"));
        assert!(snippet.contains("exe=${args%% *}; base=${exe##*/};"));
        assert!(snippet.contains(
            "case \\\"$args\\\" in *run_config.yaml|*'run_config.yaml '*) cfg=1;; esac;"
        ));
        assert!(snippet.contains(
            "if [ \\\"$base\\\" = 'mihomo' ] || [ \\\"$base\\\" = 'zephyr-mihomo' ]; then named=1; fi;"
        ));
        // `-ww` keeps a long absolute argv[0] (and therefore the managed config
        // argument) from being truncated away.
        assert!(snippet.contains("args=$(ps -ww -p $p -o args= 2>/dev/null)"));
        for var in ["$cwd", "$cfg", "$named", "$base", "$args", "$ok"] {
            assert!(
                snippet.contains(&format!("\\\"{var}\\\"")),
                "unescaped {var} inside the AppleScript literal: {snippet}"
            );
        }
    }

    #[test]
    fn test_pid_kill_commands_escape_applescript_quotes() {
        // Both snippets are embedded into `do shell script "..."`, so the shell
        // command-substitution quotes must be escaped for `AppleScript`.
        let (confirmed, legacy) = build_pid_kill_commands(
            &[1234, 5678],
            &[9012],
            "/Applications/Zephyr.app/Contents/MacOS/zephyr-mihomo",
            "/Applications/Zephyr.app/Contents/MacOS/core",
        );

        assert!(confirmed.contains("for p in 1234 5678"));
        assert!(legacy.contains("for p in 9012"));
        assert!(legacy.contains("$(lsof -a -p $p -d cwd -Fn 2>/dev/null | sed -n 's/^n//p')"));
        assert!(legacy.contains("sed -n 's/^n//p'"));

        // The confirmed loop must accept every PID discovery confirmed: the
        // executable path (`comm`) directly, or the app's core directory as the
        // working directory (a relative `./mihomo` launch). A working directory
        // alone is never enough — see `assert_rechecks_legacy_identity`, which
        // pins the guard on both loops. Without the `comm` branch a relative
        // launch would be skipped and the verified wait would time out; with a
        // bare `cwd` branch a recycled PID in the core directory would be killed.
        assert!(confirmed.contains("comm=$(ps -ww -p $p -o comm= 2>/dev/null)"));
        assert!(confirmed.contains("if [ \\\"$comm\\\" = '/Applications/Zephyr.app/Contents/MacOS/zephyr-mihomo' ] || [ \\\"$exe\\\" = '/Applications/Zephyr.app/Contents/MacOS/zephyr-mihomo' ]; then ok=1; fi;"));
        // Only the confirmed loop may kill on `argv[0]` alone, too.
        assert!(!legacy.contains("\\\"$exe\\\" ="));
        // Only the confirmed loop may kill on the executable path.
        assert!(!legacy.contains("\\\"$comm\\\" ="));
        assert_rechecks_legacy_identity(&confirmed);
        assert_rechecks_legacy_identity(&legacy);

        // A successful kill marks the run so the caller can skip the TUN route
        // teardown when nothing was actually terminated (a foreign candidate
        // that the working-directory check skipped).
        assert!(confirmed.contains("kill -9 $p 2>/dev/null && killed=1"));
        assert!(legacy.contains("kill -9 $p 2>/dev/null && killed=1"));

        // Empty lists produce empty commands (so the script stays valid).
        let (none_conf, none_leg) = build_pid_kill_commands(&[], &[], "/opt/core", "/opt/core");
        assert!(none_conf.is_empty());
        assert!(none_leg.is_empty());
    }

    #[test]
    fn test_managed_root_kill_script_escapes_applescript_quotes() {
        let exe = std::path::Path::new("/Applications/Zephyr.app/Contents/MacOS/zephyr-mihomo");

        // Both loops present: the full script must contain no unescaped `"`
        // inside the AppleScript literal.
        let script = build_managed_root_kill_script(exe, &[1234], &[5678])
            .expect("script expected for non-empty PID lists");
        assert_applescript_quotes_escaped(&script);
        // The routes are only removed when a loop actually killed something.
        assert!(script.starts_with("do shell script \"killed=0; "));
        assert!(script.contains("if [ \\\"$killed\\\" = 1 ]; then route delete 0.0.0.0/1"));
        assert!(script.contains("route delete 128.0.0.0/1"));

        // Confirmed-only and legacy-only variants must also stay escaped.
        let confirmed_only = build_managed_root_kill_script(exe, &[1234], &[])
            .expect("script expected for confirmed PIDs");
        assert_applescript_quotes_escaped(&confirmed_only);

        let legacy_only = build_managed_root_kill_script(exe, &[], &[5678])
            .expect("script expected for legacy candidates");
        assert_applescript_quotes_escaped(&legacy_only);

        // Nothing to kill: no script at all.
        assert!(build_managed_root_kill_script(exe, &[], &[]).is_none());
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

/// PIDs of processes running this app's managed core.
///
/// A process counts as managed when either:
/// - its executable is exactly the app's configured managed core, or
/// - it is a legacy launch (`mihomo` or `zephyr-mihomo` with `-d .` and a
///   `run_config.yaml` argument) whose working directory is the app's core
///   directory (verified with `lsof`).
///
/// When `root_only` is set, only root-owned processes match. Unrelated mihomo
/// services — regardless of name or arguments — never match.
#[cfg(target_os = "macos")]
fn managed_mihomo_pids_scoped(managed_exe_path: &std::path::Path, root_only: bool) -> Vec<i32> {
    let core_dir = managed_exe_path
        .parent()
        .unwrap_or(managed_exe_path)
        .to_path_buf();
    let user_matches = |user: &str| !root_only || user == "root";
    let mut pids: Vec<i32> = Vec::new();

    // 1. Exact executable path match. `-ww`: BSD `ps` caps output at 79
    // columns when stdout is not a terminal, and a truncated `comm` path never
    // equals the managed path.
    if let Ok(output) = std::process::Command::new("ps")
        .args(["-ww", "-axo", "pid,user,comm"])
        .output()
    {
        let text = String::from_utf8_lossy(&output.stdout);
        pids.extend(text.lines().filter_map(|line| {
            let trimmed = line.trim_start();
            let (pid_str, rest) = trimmed.split_once(char::is_whitespace)?;
            let (user, comm) = rest.trim_start().split_once(char::is_whitespace)?;
            let comm = comm.trim();
            if !user_matches(user) || std::path::Path::new(comm) != managed_exe_path {
                return None;
            }
            pid_str.trim().parse::<i32>().ok()
        }));
    }

    // 2. Exact executable path match via the command line (covers relative
    // launches such as `./zephyr-mihomo`, whose `comm` may not equal the
    // absolute path), followed by the legacy core-directory launch pattern.
    // `-ww` keeps `ps` from truncating a long command line: without it the
    // `run_config.yaml` argument can be cut off and the legacy pattern below
    // stops matching, so a running managed core would not be found at all.
    if let Ok(output) = std::process::Command::new("ps")
        .args(["-ww", "-axo", "pid,user,args"])
        .output()
    {
        let text = String::from_utf8_lossy(&output.stdout);
        pids.extend(text.lines().filter_map(|line| {
            let mut fields = line.split_whitespace();
            let pid_str = fields.next()?;
            let user = fields.next()?;
            if !user_matches(user) {
                return None;
            }
            let exe = fields.next()?;
            let pid = pid_str.trim().parse::<i32>().ok()?;
            if std::path::Path::new(exe) == managed_exe_path {
                return Some(pid);
            }
            // Legacy launch: `mihomo` or `zephyr-mihomo` with `-d .` and a
            // `run_config.yaml` argument, started from the app's core directory
            // (working directory verified with `lsof`).
            let basename = std::path::Path::new(exe)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or(exe);
            if basename != "mihomo" && basename != "zephyr-mihomo" {
                return None;
            }
            let args: Vec<&str> = fields.collect();
            let uses_core_dir = args
                .iter()
                .position(|a| *a == "-d")
                .is_some_and(|i| args.get(i + 1) == Some(&"."));
            let uses_managed_config = args.iter().any(|a| a.ends_with("run_config.yaml"));
            if uses_core_dir && uses_managed_config && process_cwd_is(pid, &core_dir) {
                Some(pid)
            } else {
                None
            }
        }));
    }

    pids.sort_unstable();
    pids.dedup();
    pids
}

/// PIDs of root-owned processes running this app's managed core, confirmed
/// without privileges:
/// - the configured managed executable (matched by full path or `ps args`), or
/// - a legacy launch (`mihomo` or `zephyr-mihomo` with `-d .` and a
///   `run_config.yaml` argument) whose working directory is the app's core
///   directory (verified with `lsof` when permissions allow).
#[cfg(target_os = "macos")]
fn managed_root_mihomo_pids(managed_exe_path: Option<&std::path::Path>) -> Vec<i32> {
    match managed_exe_path {
        Some(path) => managed_mihomo_pids_scoped(path, true),
        None => Vec::new(),
    }
}

/// PIDs of root-owned processes that LOOK like this app's managed core but
/// could not be confirmed without privileges: a legacy launch (`mihomo` or
/// `zephyr-mihomo` with `-d .` and a `run_config.yaml` argument) whose working
/// directory could not be verified because an unprivileged `lsof` cannot read
/// a root process's cwd on macOS.
///
/// These are candidates only: the privileged kill script re-verifies each
/// one's working directory (as root) before terminating it.
///
/// `-ww` keeps `ps` from truncating the command line, so a long `argv` still
/// exposes its trailing `run_config.yaml` argument; without it the pattern
/// below silently stops matching managed cores launched with long arguments.
///
/// Takes no executable path, and that is deliberate rather than an oversight:
/// the filter is already path-independent — `ps comm` reports a bare `mihomo`
/// for an old launch, so there is nothing to match a path against — and a
/// caller with no path at hand is exactly the case where this scan is the only
/// evidence that a root core exists. An earlier version took the path and
/// ignored it, which read as though a `None` path meant "no candidates".
#[cfg(target_os = "macos")]
fn legacy_candidate_pids() -> Vec<i32> {
    let mut pids: Vec<i32> = Vec::new();
    if let Ok(output) = std::process::Command::new("ps")
        .args(["-ww", "-axo", "pid,user,args"])
        .output()
    {
        let text = String::from_utf8_lossy(&output.stdout);
        pids.extend(text.lines().filter_map(|line| {
            let mut fields = line.split_whitespace();
            let pid_str = fields.next()?;
            let user = fields.next()?;
            if user != "root" {
                return None;
            }
            let exe = fields.next()?;
            let basename = std::path::Path::new(exe)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or(exe);
            if basename != "mihomo" && basename != "zephyr-mihomo" {
                return None;
            }
            let args: Vec<&str> = fields.collect();
            let uses_core_dir = args
                .iter()
                .position(|a| *a == "-d")
                .is_some_and(|i| args.get(i + 1) == Some(&"."));
            let uses_managed_config = args.iter().any(|a| a.ends_with("run_config.yaml"));
            if uses_core_dir && uses_managed_config {
                pid_str.trim().parse::<i32>().ok()
            } else {
                None
            }
        }));
    }
    pids.sort_unstable();
    pids.dedup();
    // Drop candidates a previous privileged run in this process already
    // re-verified as foreign, so they stop re-triggering the administrator
    // dialog on every start. See PRIVILEGED_LEGACY_CHECKED.
    if let Ok(already_checked) = PRIVILEGED_LEGACY_CHECKED.lock() {
        pids.retain(|pid| !already_checked.contains(pid));
    }
    pids
}

/// Legacy candidate PIDs that a privileged run has already re-verified in this
/// process.
///
/// The privileged script re-checks each candidate's working directory as root
/// and deliberately skips one that turns out to belong to a foreign core, but
/// the app only observes the script's exit status — never which PIDs it skipped.
/// Without this record the same foreign PID re-triggers the administrator dialog
/// on *every* core start (profile switch, resume restart, forced restart) and the
/// user can never get past it.
///
/// Entries are added only when the script actually ran, so a cancelled prompt can
/// ask again, and they are safe to keep for the lifetime of the process: a PID
/// re-verified as foreign cannot become the app's own core later unless the OS
/// recycles it. The filter only decides *when* the optional cleanup is offered;
/// the script still re-verifies every PID it is actually given.
#[cfg(target_os = "macos")]
static PRIVILEGED_LEGACY_CHECKED: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashSet<i32>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashSet::new()));

/// Record that a privileged run has re-verified these legacy candidates as root.
///
/// Must only be called once the script has actually run: a cancelled
/// authorization has verified nothing, and the user should be asked again.
#[cfg(target_os = "macos")]
fn remember_privileged_legacy_checked(candidates: &[i32]) {
    if let Ok(mut already_checked) = PRIVILEGED_LEGACY_CHECKED.lock() {
        already_checked.extend(candidates.iter().copied());
    }
}

/// Check if there is a root-owned mihomo process running our managed core executable
/// (confirmed, or a legacy candidate awaiting privileged verification).
#[cfg(target_os = "macos")]
pub(crate) fn has_managed_root_mihomo(managed_exe_path: Option<&std::path::Path>) -> bool {
    let Some(path) = managed_exe_path else {
        return false;
    };
    !managed_root_mihomo_pids(Some(path)).is_empty() || !legacy_candidate_pids().is_empty()
}

/// Whether a root-owned process running *this app's* managed core executable is
/// confirmed alive without privileges.
///
/// Unlike [`has_managed_root_mihomo`], legacy candidates are excluded: an
/// unprivileged scan cannot read a root process's working directory, so a
/// candidate may belong to a different install (e.g. another macOS user
/// running its own root core with `-d .` and `run_config.yaml`). The privileged
/// kill script skips such a foreign process, so letting a candidate block a
/// decision would make an unrelated service block startup, TUN disable and
/// stop — exactly what the managed-scope cleanup exists to prevent. Use
/// [`has_managed_root_mihomo`] only where an unverified candidate is worth a
/// (harmless) privileged cleanup attempt.
#[cfg(target_os = "macos")]
pub(crate) fn has_confirmed_root_mihomo(managed_exe_path: Option<&std::path::Path>) -> bool {
    let Some(path) = managed_exe_path else {
        return false;
    };
    !managed_root_mihomo_pids(Some(path)).is_empty()
}

#[cfg(not(target_os = "macos"))]
#[allow(dead_code)]
pub(crate) const fn has_confirmed_root_mihomo(_managed_exe_path: Option<&std::path::Path>) -> bool {
    false
}

/// Whether the process with `pid` has `expected_dir` as its working directory.
#[cfg(target_os = "macos")]
fn process_cwd_is(pid: i32, expected_dir: &std::path::Path) -> bool {
    let Ok(output) = std::process::Command::new("lsof")
        .args(["-a", "-p", &pid.to_string(), "-d", "cwd", "-Fn"])
        .output()
    else {
        return false;
    };
    let text = String::from_utf8_lossy(&output.stdout);
    text.lines()
        .filter_map(|line| line.strip_prefix('n'))
        .any(|path| std::path::Path::new(path) == expected_dir)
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
    let mut child = std::process::Command::new("osascript")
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
    log_path: &str,
    uid: u32,
) -> Result<String, String> {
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
    let escaped_log_path = shell_escape_single(log_path);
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
        r#"do shell script "{kill_prefix}sleep 0.3; [ -L '/Library/Logs/Zephyr' ] && rm -f '/Library/Logs/Zephyr'; mkdir -p -m 0755 '/Library/Logs/Zephyr'; chown root:wheel '/Library/Logs/Zephyr' 2>/dev/null; chmod 0755 '/Library/Logs/Zephyr'; rm -f '{escaped_log_path}'; : > '{escaped_log_path}'; chown {uid} '{escaped_log_path}'; chmod 600 '{escaped_log_path}'; cd '{escaped_config_dir}' && '{escaped_core_path}' {arguments} >> '{escaped_log_path}' 2>&1 &" with administrator privileges"#,
    );

    Ok(script)
}

/// Build the shell snippets that re-verify each managed PID inside the
/// privileged script before sending SIGKILL.
///
/// The PID list is collected before the authorization dialog, so each entry is
/// re-checked immediately before the kill. Two properties have to hold at once:
///
/// * **No false negatives.** The accepted criteria must cover every way
///   [`managed_mihomo_pids_scoped`] confirmed the PID — the executable path in
///   `comm` or `argv[0]`, or (for a relative `./mihomo` launch) the app's core directory as
///   the working directory — otherwise [`kill_managed_root_mihomo_as_root_verified`]
///   keeps waiting for a process the script deliberately skipped and every
///   caller (TUN start/stop, core update) fails with a timeout.
/// * **No false positives.** A working directory alone must never authorize a
///   kill: between collection and the kill the PID can be recycled, or the
///   process can have exec'd something else while keeping that directory.
///   So the working-directory path additionally re-verifies the legacy launch
///   identity — `argv[0]`'s basename is `mihomo`/`zephyr-mihomo` and the managed
///   `run_config.yaml` is still an argument — which is exactly what discovery
///   required (`-d .` is left out: it adds nothing once the config file and the
///   core directory are both confirmed, and rejecting it could skip our own
///   core). Checking only `comm` would skip PIDs discovery matched another way.
///
/// `-ww` keeps `ps` from truncating a long absolute `argv[0]`, which would
/// otherwise hide the managed config file.
///
/// A successful kill sets the shell variable `killed`, which the caller uses to
/// decide whether the TUN routes may be torn down: a skipped (foreign) candidate
/// must leave them alone.
///
/// The snippets are embedded into `do shell script "..."`, an `AppleScript`
/// string literal delimited by double quotes, so every literal `"` inside them
/// MUST be escaped as `\"` for `AppleScript` (written `\\\"` in Rust source);
/// otherwise the `AppleScript` literal ends early and `osascript` fails. The
/// returned strings are raw shell text (no `AppleScript` wrapper).
///
/// Pure string manipulation, so it is compiled (and unit-tested) on every
/// platform; the privileged scripts themselves are macOS-only.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn build_pid_kill_commands(
    confirmed: &[i32],
    legacy: &[i32],
    core_escaped: &str,
    core_dir_escaped: &str,
) -> (String, String) {
    // Identity probe shared by both loops: re-read `comm`, the full `argv` and
    // the working directory, then reduce them to the two legacy signals. The
    // basename of `argv[0]` is taken with shell parameter expansion (`=`
    // context), so it neither splits nor globs a hostile argument list.
    let probe = concat!(
        "comm=$(ps -ww -p $p -o comm= 2>/dev/null); ",
        "args=$(ps -ww -p $p -o args= 2>/dev/null); ",
        "cwd=$(lsof -a -p $p -d cwd -Fn 2>/dev/null | sed -n 's/^n//p'); ",
        "exe=${args%% *}; base=${exe##*/}; ",
        "cfg=0; case \\\"$args\\\" in *run_config.yaml|*'run_config.yaml '*) cfg=1;; esac; ",
        "named=0; ",
        "if [ \\\"$base\\\" = 'mihomo' ] || [ \\\"$base\\\" = 'zephyr-mihomo' ]; then named=1; fi; ",
    );
    let join_pids = |pids: &[i32]| {
        pids.iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(" ")
    };
    // The working directory only authorises a kill together with the legacy
    // launch identity: a recycled PID that merely happens to sit in the core
    // directory must not be terminated.
    let cwd_ok = format!(
        "if [ \\\"$cwd\\\" = '{core_dir_escaped}' ] && [ \\\"$cfg\\\" = 1 ] && [ \\\"$named\\\" = 1 ]; then ok=1; fi; "
    );
    let kill_tail = "if [ \\\"$ok\\\" = 1 ]; then kill -9 $p 2>/dev/null && killed=1; fi; done;";

    let confirmed_cmd = if confirmed.is_empty() {
        String::new()
    } else {
        // Discovery confirms a PID by `comm` or by `argv[0]` equal to the
        // managed path (a relative launch's `comm` can differ), so both count.
        let comm_ok = format!(
            "if [ \\\"$comm\\\" = '{core_escaped}' ] || [ \\\"$exe\\\" = '{core_escaped}' ]; then ok=1; fi; "
        );
        format!(
            "for p in {}; do {} ok=0; {} {} {}",
            join_pids(confirmed),
            probe,
            comm_ok,
            cwd_ok,
            kill_tail
        )
    };
    let legacy_cmd = if legacy.is_empty() {
        String::new()
    } else {
        format!(
            "for p in {}; do {} ok=0; {} {}",
            join_pids(legacy),
            probe,
            cwd_ok,
            kill_tail
        )
    };
    (confirmed_cmd, legacy_cmd)
}

/// Compose the privileged script that terminates this app's managed root core.
///
/// The script re-verifies each PID immediately before SIGKILL (confirmed PIDs
/// must still show the managed executable; otherwise the legacy launch identity
/// must still hold — core directory as working directory plus argv[0] named
/// `mihomo`/`zephyr-mihomo` and the managed `run_config.yaml` argument — `lsof`
/// works here because the script runs as root), then removes the TUN routes.
/// Returns `None` when there is nothing to kill.
///
/// The snippets are embedded into `do shell script "..."`, an `AppleScript` string
/// literal delimited by double quotes, so every literal `"` inside them MUST be
/// escaped as `\"` for `AppleScript`; otherwise the literal ends early and
/// `osascript` fails with a syntax error. Covered by
/// `test_managed_root_kill_script_escapes_applescript_quotes`.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn build_managed_root_kill_script(
    exe: &std::path::Path,
    confirmed: &[i32],
    candidates: &[i32],
) -> Option<String> {
    if confirmed.is_empty() && candidates.is_empty() {
        return None;
    }
    let core_escaped = shell_escape_single(&exe.to_string_lossy());
    let core_dir_escaped = shell_escape_single(&exe.parent().unwrap_or(exe).to_string_lossy());
    let (confirmed_cmd, legacy_cmd) =
        build_pid_kill_commands(confirmed, candidates, &core_escaped, &core_dir_escaped);
    let mut parts: Vec<String> = Vec::new();
    if !confirmed_cmd.is_empty() {
        parts.push(confirmed_cmd);
    }
    if !legacy_cmd.is_empty() {
        parts.push(legacy_cmd);
    }
    // Tear down the split-default routes only when a loop above actually
    // terminated an app-owned core. A legacy candidate whose working directory
    // is not the app's core directory (a foreign root core) is skipped, and
    // removing its routes would break that unrelated service's TUN.
    Some(format!(
        r#"do shell script "killed=0; {body} sleep 0.3; if [ \"$killed\" = 1 ]; then route delete 0.0.0.0/1 2>/dev/null; route delete 128.0.0.0/1 2>/dev/null; fi; true" with administrator privileges"#,
        body = parts.join(" ")
    ))
}

/// Kill only root-owned processes running this app's managed core (matched by
/// PID), leaving unrelated root mihomo services untouched. Also cleans up TUN
/// interface and routes. Returns `Ok(())` when no managed root process exists.
///
/// The PID list is collected before the authorization dialog, so the script
/// re-verifies each PID immediately before sending SIGKILL:
/// - confirmed PIDs must still show the managed executable in `ps comm` or
///   as `argv[0]`;
/// - otherwise the legacy launch identity must still hold: the app's core
///   directory as working directory (verified with `lsof`, which runs with
///   privileges here and can therefore read root processes) together with an
///   `argv[0]` named `mihomo`/`zephyr-mihomo` and a `run_config.yaml` argument.
#[cfg(target_os = "macos")]
pub fn kill_managed_root_mihomo_as_root(
    managed_exe_path: Option<&std::path::Path>,
) -> Result<(), String> {
    let Some(exe) = managed_exe_path else {
        return Ok(());
    };
    let confirmed = managed_root_mihomo_pids(Some(exe));
    let candidates = legacy_candidate_pids();
    let Some(script) = build_managed_root_kill_script(exe, &confirmed, &candidates) else {
        return Ok(());
    };
    let result = run_privileged_shell_script(&script);
    if result.is_ok() {
        // The script re-verified every candidate as root while it had the
        // privileges to do so. Remember them so a candidate that was skipped as
        // foreign does not prompt again on the next start, while a genuinely new
        // PID still triggers.
        remember_privileged_legacy_checked(&candidates);
    }
    result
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
/// [`kill_managed_root_mihomo_as_root`] only reports whether the privileged
/// *script* ran: the script suppresses per-PID kill failures (`2>/dev/null`) and
/// always exits successfully, so `Ok(())` is not proof that the process died.
/// A caller that trusted it would clear the TUN flag while the root core keeps
/// running and holding the configured ports.
///
/// Only the executable-confirmed set can block here. A legacy candidate's
/// working directory cannot be read without privileges, so it may be a foreign
/// root core that the script deliberately skipped; treating it as "still
/// running" would make an unrelated service block the caller.
///
/// The scan is blocking; run it on a blocking task.
#[cfg(target_os = "macos")]
pub fn kill_managed_root_mihomo_as_root_verified(
    managed_exe_path: Option<&std::path::Path>,
) -> Result<(), String> {
    let script_result = kill_managed_root_mihomo_as_root(managed_exe_path);
    // A script failure (most often a cancelled authorization prompt) only
    // matters when this app's own managed core is confirmed alive. When only
    // unverified legacy candidates triggered the prompt, the script skipped
    // them and the caller must not fail — otherwise a foreign root core (e.g.
    // another install) would break startup, TUN disable and stop.
    if let Err(err) = script_result {
        if has_confirmed_root_mihomo(managed_exe_path) {
            return Err(err);
        }
    }
    wait_for_confirmed_root_exit(managed_exe_path)
}

/// Wait until no executable-confirmed managed root core remains, or fail after
/// [`ROOT_KILL_VERIFY_TIMEOUT_MS`]. Blocking.
#[cfg(target_os = "macos")]
fn wait_for_confirmed_root_exit(managed_exe_path: Option<&std::path::Path>) -> Result<(), String> {
    let mut waited = 0;
    while has_confirmed_root_mihomo(managed_exe_path) {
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
    // Scope the privileged cleanup to this app's managed core: unrelated root
    // mihomo services must never be killed, and a self-restarting external
    // service must not be able to block TUN from being disabled.
    //
    // Unlike the start/stop paths, a failed privileged run (most often a
    // cancelled administrator dialog) always fails the disable. The script only
    // runs when there is a candidate to re-verify, and an unconfirmed legacy
    // candidate may be this app's own core launched by an older version: only
    // the script can tell, so without it TUN must not be recorded as off. The
    // user cancelled, so reporting a cancelled disable is accurate either way.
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

/// Tauri command to disable TUN mode on non-macOS platforms
/// TUN mode is handled differently on Windows/Linux and doesn't require root
#[tauri::command]
#[cfg(not(target_os = "macos"))]
#[allow(clippy::needless_pass_by_value)]
pub async fn disable_tun_cmd(app: tauri::AppHandle) -> Result<(), String> {
    // On Windows/Linux, TUN is handled via config change, no need for root kill
    // Just update the config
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
    sync_tun_settings_with_epoch(app, enable).map(|_| ())
}

/// [`sync_tun_settings`], returning the override it dropped and the
/// live-state generation the drop produced, both read under the same lock
/// as the drop: a reconciliation that publishes right before is the value
/// returned (not lost to an older snapshot), and one right after cannot be
/// mistaken for the drop.
pub fn sync_tun_settings_with_epoch(
    app: &AppHandle,
    enable: bool,
) -> Result<(Option<bool>, u64), String> {
    crate::commit_settings(app, |s| s.tun_enabled = Some(enable))?;
    // The preference a TUN flow just recorded is the state the core
    // is in (or is about to be restarted into) on the user's own
    // behalf, so a live override an override script left behind must
    // not shadow it.
    let mut guard = lock_live_tun_override();
    let dropped = guard.0.take();
    guard.1 = guard.1.wrapping_add(1);
    Ok((dropped, guard.1))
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
        return Err("TUN_RECORD_RETIRED: the observed core is no longer current".to_owned());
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
    let _config = crate::config_manager::lock_run_config_within(Duration::from_secs(5))
        .map_err(|error| tun_config_lock_error(&error))?;
    let stop_epoch = super::core_process::user_stop_count();
    {
        let state = app.state::<super::CoreState>();
        let core = crate::backend_event::lock_best_effort(&state.0);
        require_confirmed_tun_runtime(&core)?;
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

/// Record the TUN preference for a state a caller has applied — or, with
/// `already_applied: false`, is about to apply.
///
/// [`set_tun_enabled`] is the command for "make the core like this"; this one
/// is for the flows that handle the core themselves — the privileged macOS
/// restart, the non-macOS config patch, the Linux permission-gated restart —
/// and need the setting recorded. A confirmed live value also updates only
/// `tun.enable` in `run_config.yaml`, so unrelated path reloads retain it.
///
/// It exists so `patch_settings` can reject a non-null `tun_enabled`: a generic
/// settings write is not aware that the flag describes the *running* core, and a
/// stale or racing one could persist a value that disagrees with it. macOS
/// startup reads this flag to choose the TUN path.
///
/// `already_applied` decides what a failed `settings.json` write leaves
/// behind. When the core is already in the recorded state, the in-memory
/// preference is updated even then: the error only tells the caller to warn
/// that the saved preference is stale, so the next launch could pick the
/// wrong path. The Linux permission-grant flow is the one caller that
/// records *before* its restart, and it aborts on a failed write precisely
/// so the state stays exactly as it was — for it a failed write must leave
/// memory unchanged too, or the next core start would bring TUN up on a
/// preference the user was just told did not take effect.
#[tauri::command]
#[allow(clippy::needless_pass_by_value)]
pub async fn record_tun_enabled(
    app: tauri::AppHandle,
    enable: bool,
    already_applied: bool,
    expected_instance: Option<u64>,
) -> Result<(), String> {
    tokio::task::spawn_blocking(move || {
        if !already_applied {
            return sync_tun_settings(&app, enable);
        }
        let _config = crate::config_manager::lock_run_config_within(Duration::from_secs(5))
            .map_err(|error| tun_config_lock_error(&error))?;
        let state = app.state::<super::CoreState>();
        let (port, secret, instance, launch_config) = {
            let core = crate::backend_event::lock_best_effort(&state.0);
            require_current_tun_record(&core, expected_instance, enable)?;
            (
                core.last_port(),
                core.last_secret().to_owned(),
                core.started_at(),
                core.confirmed_runtime_config()
                    .filter(|_| {
                        core.last_port() == Some(0) && core.process().is_none() && is_tun_mode()
                    })
                    .map(str::to_owned),
            )
        };
        if crate::prism::pipeline::core_start_in_progress() {
            return Err("TUN_RECORD_RETIRED: core configuration is changing".to_owned());
        }
        if port == Some(0)
            && !(cfg!(target_os = "macos")
                && instance.is_some()
                && launch_config
                    .as_deref()
                    .is_some_and(|source| extract_tun_enabled_from_yaml(source) == enable))
        {
            return Err(
                "TUN_RECORD_UNCONFIRMED: no confirmed controller-disabled launch".to_owned(),
            );
        }
        if let Some(controller_port) = port.filter(|value| *value != 0) {
            let client = reqwest::blocking::Client::builder()
                .no_proxy()
                .connect_timeout(Duration::from_secs(1))
                .timeout(Duration::from_secs(5))
                .build()
                .map_err(|error| error.to_string())?;
            let live = crate::kernel::control::ClashApi::new(controller_port, &secret)
                .request_blocking(&client, &zephyr_kernel::ClashRequest::get_configs())
                .send()
                .and_then(reqwest::blocking::Response::error_for_status)
                .and_then(reqwest::blocking::Response::json::<serde_json::Value>)
                .map_err(|error| format!("TUN_RECORD_UNCONFIRMED: {}", error.without_url()))?;
            if zephyr_kernel::ClashDialect::Mihomo.config_tun_enabled(&live) != Some(enable) {
                return Err(
                    "TUN_RECORD_UNCONFIRMED: the running core has a different TUN state".to_owned(),
                );
            }
        }
        let _cleanup = super::core_process::RUN_CONFIG_CLEANUP_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // Revalidate after I/O, then keep identity stable through publication.
        let core = crate::backend_event::lock_best_effort(&state.0);
        require_current_tun_record(&core, expected_instance, enable)?;
        if core.last_port() != port
            || core.last_secret() != secret
            || core.started_at() != instance
            || crate::prism::pipeline::core_start_in_progress()
        {
            return Err("TUN_RECORD_RETIRED: the observed core is no longer current".to_owned());
        }
        let runtime_saved = if port.is_some() {
            resolve_app_paths(&app).and_then(|paths| {
                let path = paths.core_dir.join("run_config.yaml");
                let source = std::fs::read_to_string(&path).map_err(|error| error.to_string())?;
                let updated = record_tun_in_yaml(&source, enable)?;
                write_file_secure(&path, &updated)?;
                crate::prism::host::invalidate_rule_insert_cache();
                Ok(())
            })
        } else {
            Ok(())
        };
        let saved = if enable {
            record_tun_started(&app)
        } else {
            record_tun_disabled(&app)
        };
        drop(core);
        runtime_saved.map_err(|error| {
            format!(
                "TUN_RECORD_APPLIED: TUN was applied, but saving the runtime configuration failed: {error}"
            )
        })?;
        if saved {
            Ok(())
        } else {
            Err("TUN_RECORD_APPLIED: TUN was applied, but saving that preference failed".to_owned())
        }
    })
    .await
    .map_err(|error| format!("TUN preference save task failed: {error}"))?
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
/// frontend sync runs to repaint it, and the menu rebuild stays
/// lightweight-only for the same reason. Call this only after the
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

/// The `tun_enabled` preference saved in `settings.json`, when it has one.
#[cfg(any(target_os = "windows", test))]
fn saved_tun_pref(settings_file: &std::path::Path) -> Option<bool> {
    let text = std::fs::read_to_string(settings_file).ok()?;
    let value: serde_json::Value = serde_json::from_str(&text).ok()?;
    value.get("tun_enabled")?.as_bool()
}

/// Initialize TUN mode flag from config file (call at app startup)
pub fn init_tun_mode_from_config(app: &AppHandle) -> Result<(), String> {
    let paths = resolve_app_paths(app)?;
    let config_file = paths.core_dir.join("run_config.yaml");

    if !config_file.exists() {
        return Ok(());
    }

    let content =
        std::fs::read_to_string(&config_file).map_err(|e| format!("Failed to read config: {e}"))?;

    // Check if TUN is enabled in config. On Windows an elevated session leaves
    // `tun: enable: true` behind, but a normal launch starts the core without
    // TUN (see `Settings::to_global_prefs`): the flag must say so too. The
    // other way round, the normal instance that relaunched as administrator
    // wrote `tun: false`, and the elevated core starts with the saved
    // preference instead: follow that preference when there is one.
    let in_config = extract_tun_enabled_from_yaml(&content);
    #[cfg(target_os = "windows")]
    let tun_enabled = crate::elevation::is_elevated()
        && saved_tun_pref(&paths.app_data_dir.join("settings.json")).unwrap_or(in_config);
    #[cfg(not(target_os = "windows"))]
    let tun_enabled = in_config;

    set_tun_mode(tun_enabled);
    emit_info!(
        System,
        SYS_TUN_FAILED,
        "TUN mode initialized from config: {tun_enabled}"
    );

    Ok(())
}

/// Tauri command to restart mihomo core with root privileges on macOS for TUN mode
/// Returns the secret for frontend to update
#[tauri::command]
#[cfg(target_os = "macos")]
pub async fn restart_core_as_root_cmd(
    app: tauri::AppHandle,
    enable_tun: bool,
) -> Result<String, String> {
    // A stop the user begins while this restart waits for the lock below
    // cancels it: the restart asked for before that stop no longer runs.
    let stops_before = super::core_process::user_stop_begins();
    // One privileged start at a time: a core start runs its own root start
    // under this lock, and two authorization scripts at once would each
    // kill the other's core.
    let _start_guard =
        super::wait_for_start_lock(&super::CORE_START_LOCK, super::StartLockWait::Bounded)
            .await
            .ok_or_else(|| super::CORE_ALREADY_STARTING.to_owned())?;
    // A stop of the user's still running is cleaning up the core this
    // restart replaces: as a start does, the restart lets it finish first,
    // instead of racing its kill with the authorization script.
    if !super::core_process::wait_for_running_stops().await {
        return Err(super::core_process::CORE_STILL_STOPPING.to_owned());
    }
    let stop_epoch = super::core_process::user_stop_count();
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
    let restarted = restart_core_as_root_with_config(&app, enable_tun, stop_epoch, None).await;
    if let Some(error) = restarted.as_ref().err().filter(|error| error.script_ran()) {
        // The helper may have replaced the tracked child before failing.
        // Its old diagnostic route is no longer evidence of a live listener.
        // Recovery/adoption will confirm a surviving or restarted core.
        let state = app.state::<super::CoreState>();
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
        if let Ok((secret, launch_content)) = &restarted {
            adopt_toggled_root_core(&app, secret, launch_content).await;
            return stop_root_core_after_user_stop(&app, secret).await;
        }
        return Err(super::core_process::CORE_STOPPED_MEANWHILE.to_owned());
    }
    let (secret, launch_content) = restarted.map_err(|e| {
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
    adopt_toggled_root_core(&app, &secret, &launch_content).await;
    // A stop that ran while the adoption awaited the old child's exit found
    // no root core to stop yet, and the adoption then marked it running:
    // stop it now, as when the stop came during the authorization.
    if user_stopped() {
        return stop_root_core_after_user_stop(&app, &secret).await;
    }
    drop(config_start);
    crate::speed_test::notify_reloaded(&app);
    Ok(secret)
}

/// Stop the root core a TUN restart brought up after the user stopped the
/// core meanwhile. Reports the restart (TUN on, core running) only when the
/// stop failed and the core is still tracked; otherwise the stop.
#[cfg(target_os = "macos")]
async fn stop_root_core_after_user_stop(app: &AppHandle, secret: &str) -> Result<String, String> {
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
            return Ok(secret.to_owned());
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
async fn adopt_toggled_root_core(app: &AppHandle, secret: &str, launch_content: &str) {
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
pub async fn restart_core_as_root_cmd(
    _app: tauri::AppHandle,
    _enable_tun: bool,
) -> Result<String, String> {
    Ok(String::new())
}

/// Grant `CAP_NET_ADMIN` capability to the mihomo binary on Linux and install
/// a `PolicyKit` rule to allow DNS/route configuration without password prompts.
/// Uses pkexec to prompt for authentication once, then runs setcap
/// and installs the polkit rule file.
#[tauri::command]
#[cfg(target_os = "linux")]
pub async fn grant_linux_tun_permission(app: tauri::AppHandle) -> Result<(), String> {
    use super::core_process::get_core_exe_path;
    let core_path = get_core_exe_path(&app)?;
    let core_path_str = core_path
        .to_str()
        .ok_or_else(|| "Core path contains invalid UTF-8".to_owned())?;

    emit_info!(
        System,
        SYS_TUN_FAILED,
        "Granting CAP_NET_ADMIN and installing polkit rule for: {core_path_str}"
    );

    // `whoami` may spawn a process and pkexec waits for the user to
    // authenticate: run both on the blocking pool, not an async worker.
    let core_path_owned = core_path_str.to_owned();
    let output = tokio::task::spawn_blocking(move || {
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
        Ok(())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr);
        if stderr.contains("Request dismissed")
            || stderr.contains("canceled")
            || stderr.contains("cancelled")
        {
            Err("canceled".to_owned())
        } else {
            Err(format!("permission grant failed: {stderr}"))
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
pub async fn grant_linux_tun_permission(_app: tauri::AppHandle) -> Result<(), String> {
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
