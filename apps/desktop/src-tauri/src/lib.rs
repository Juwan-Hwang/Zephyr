// desktop crate 非 FFI 库，覆盖 workspace 的 needless_pass_by_value = "allow"。
// core/core-ffi 是 FFI 库需要 allow，desktop 用源码级属性重新启用 deny。
#![deny(clippy::needless_pass_by_value)]
// 测试模块中允许 unwrap/expect/indexing/panic，避免在每个测试文件重复 #[allow]。
#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::indexing_slicing,
        clippy::panic
    )
)]

pub mod autostart;
#[macro_use]
pub mod backend_event;
pub mod backup;
pub mod config_manager;
pub mod core_event_bridge;
pub mod core_manager;
pub mod deep_link;
pub mod elevation;
pub mod global_shortcut;
pub mod kernel;
pub mod minisign_verify;
pub mod network_coordinator;
pub mod notices;
pub mod os_notification;
pub mod prism;
pub mod process_icon;
pub mod runtime_dns;
pub mod service_mode;
pub mod speed_test;
pub mod sys_proxy;
pub mod tray;
pub mod updater;
pub mod uwp_loopback;
#[cfg(target_os = "windows")]
pub mod webview_recovery;
#[cfg(target_os = "windows")]
mod windows_window_guard;

use config_manager::{read_config, update_config};
use core_manager::core::subscription_scheduler::start_scheduler;
use core_manager::{
    decrypt_all_profiles, delete_config, disable_tun_cmd, download_sub, download_sub_batch,
    encrypt_all_profiles, ensure_app_storage, export_logs, fetch_text, get_core_uptime,
    get_core_version, grant_linux_tun_permission, init_tun_mode_from_config,
    is_machine_key_persisted, kill_all_mihomo_as_root_cmd, list_configs, open_config_folder,
    open_log_folder, read_config_file, rename_config, set_tun_enabled, start_core, stop_core,
    update_config_url, update_subscription_fetch_as, update_subscription_interval,
    update_subscription_private_network, update_subscription_ua, write_config_file, CoreData,
    CoreState,
};
use global_shortcut::ShortcutRegistry;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use sys_proxy::{
    clear_sys_proxy, disable_sysproxy, enable_sysproxy, get_sys_proxy, has_sysproxy_ownership,
    is_sysproxy_owned_active, restore_sys_proxy,
};
use tauri::Manager as _;
#[cfg(desktop)]
use tauri_plugin_autostart::Builder as AutostartBuilder;
use tauri_plugin_window_state::WindowExt as _;
use tray::{change_tray_icon, init_tray, update_tray_full_menu, TrayState};
use updater::{
    end_update_hold, get_latest_client_version, get_latest_client_versions, get_latest_version,
    set_page_busy, update_client, update_core, update_geo_data,
};
use uwp_loopback::exempt_uwp_apps;

/// Window state aspects to persist across sessions.
///
/// Excludes `FULLSCREEN` and `DECORATIONS` — the app uses custom frameless
/// decorations (`decorations: false`) and does not support fullscreen mode.
const WINDOW_STATE_FLAGS: tauri_plugin_window_state::StateFlags =
    tauri_plugin_window_state::StateFlags::SIZE
        .union(tauri_plugin_window_state::StateFlags::POSITION)
        .union(tauri_plugin_window_state::StateFlags::MAXIMIZED);

/// Rate limiter for Tauri commands
pub struct RateLimiter {
    calls: Mutex<HashMap<String, Instant>>,
}

impl Default for RateLimiter {
    fn default() -> Self {
        Self::new()
    }
}

impl RateLimiter {
    #[must_use]
    pub fn new() -> Self {
        Self {
            calls: Mutex::new(HashMap::new()),
        }
    }

    /// Reset rate limit for a specific command (e.g. after core stops)
    pub fn reset(&self, command: &str) {
        let mut calls = self
            .calls
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        calls.remove(command);
    }

    /// Check if a command can be executed (returns true if allowed, false if rate limited)
    /// Also cleans up expired entries to prevent unbounded memory growth
    pub fn check_rate_limit(&self, command: &str, min_interval_ms: u64) -> bool {
        let mut calls = self
            .calls
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let now = Instant::now();

        // Clean up entries older than 1 minute to prevent unbounded growth
        calls.retain(|_, last_call| now.duration_since(*last_call) < Duration::from_secs(60));

        if let Some(last_call) = calls.get(command) {
            let elapsed = now.duration_since(*last_call);
            if elapsed < Duration::from_millis(min_interval_ms) {
                return false;
            }
        }

        calls.insert(command.to_owned(), now);
        true
    }
}

/// Macro to simplify rate limiting in commands
#[macro_export]
macro_rules! rate_limit {
    ($limiter:expr, $cmd:expr, $ms:expr) => {
        if !$limiter.check_rate_limit($cmd, $ms) {
            let msg = format!(
                "{} rate limited (min {}ms interval), please wait",
                $cmd, $ms
            );
            emit_warn!(Core, CORE_START_FAILED, "RateLimit: {msg}");
            return Err(msg);
        }
    };
}

#[derive(Serialize, Deserialize, Clone, Default)]
pub(crate) struct Settings {
    close_to_tray: bool,
    auto_update: bool,
    #[serde(default)]
    auto_update_client: bool,
    autostart: bool,
    theme: Option<String>,
    last_config: Option<String>,
    #[serde(default)]
    custom_args: Vec<String>,
    #[serde(default)]
    kernel: zephyr_kernel::KernelSelection,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    kernel_mirror: Option<String>,
    #[serde(default)]
    kernel_args: std::collections::BTreeMap<zephyr_kernel::KernelKind, Vec<String>>,
    #[serde(default)]
    kernel_channel: std::collections::BTreeMap<zephyr_kernel::KernelKind, KernelChannel>,
    #[serde(default)]
    node_federation: Option<bool>,
    // Missing enables managed TUN request checks. A stored true is a stronger
    // requirement and must never be satisfied by an application-level check.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "disconnect_policy"
    )]
    protect_during_disconnect: Option<bool>,
    #[serde(default)]
    dns_nameservers: Option<Vec<String>>,
    #[serde(default)]
    dns_fallbacks: Option<Vec<String>>,
    #[serde(default)]
    auto_apply: bool,
    #[serde(default)]
    ui_scale: f64,
    #[serde(default)]
    config_order: Vec<String>,
    /// Per-profile last selected proxy (v2: group + node).
    /// Key: profile filename (e.g., "my-sub.yaml")
    /// Value: JSON string { "group": "...", "node": "..." }
    /// Legacy format: plain node name string (auto-migrated on read)
    #[serde(default)]
    last_proxy_selection: std::collections::HashMap<String, String>,
    /// Per-profile preferred primary group name.
    /// Key: profile filename, Value: group name
    #[serde(default)]
    primary_group_preference: std::collections::HashMap<String, String>,
    /// Custom User-Agent for subscription downloads (used by scheduler).
    /// Set by frontend when user configures a fake client UA.
    #[serde(default)]
    subscription_user_agent: Option<String>,
    /// Hide proxy nodes that are unavailable (timeout) in the proxy list.
    #[serde(default)]
    hide_timeout_nodes: bool,
    /// Address the latency test asks for through each node; `None` uses the
    /// built-in default.
    #[serde(default)]
    latency_test_url: Option<String>,
    /// File the download speed test fetches; `None` uses the built-in default.
    #[serde(default)]
    speed_test_url: Option<String>,
    /// Longest a download speed test runs for one node, in seconds.
    #[serde(default)]
    speed_test_max_secs: Option<u32>,
    /// Offer the download speed test on the proxies page (off by default).
    /// Only the frontend reads it: the hidden speed-test listener stays, since
    /// the exit-address lookup uses it too.
    #[serde(default)]
    speed_test_enabled: bool,
    /// Show the address sites see (looked up through the proxy) beside the
    /// current node.
    #[serde(default)]
    show_exit_ip: bool,
    /// Hosts and domains the system proxy skips, one entry each, as the user
    /// typed them in the settings page. The frontend joins them with the
    /// platform's separator when it turns the system proxy on.
    #[serde(default)]
    sys_proxy_bypass: Vec<String>,
    /// Whether the system proxy also skips local network addresses
    /// (localhost, 127.*, 10.*, 172.16-31.*, 192.168.*, `<local>`); `None`
    /// means the default, on.
    #[serde(default)]
    sys_proxy_bypass_local: Option<bool>,
    /// Receive official notices; `None` means the default, on.
    #[serde(default)]
    notices_enabled: Option<bool>,
    // --- Global user preferences (applied to all profiles) ---
    /// Proxy mode: rule, global, or direct.
    #[serde(default)]
    mode: Option<String>,
    /// TUN mode enabled.
    #[serde(default)]
    tun_enabled: Option<bool>,
    /// Mixed port for HTTP/SOCKS proxy.
    #[serde(default)]
    mixed_port: Option<u16>,
    /// SOCKS port.
    #[serde(default)]
    socks_port: Option<u16>,
    /// HTTP port (currently read-only; `mixed_port` covers HTTP+SOCKS).
    /// Reserved for future use if separate HTTP port UI is needed.
    #[serde(default)]
    http_port: Option<u16>,
    /// IPv6 enabled.
    #[serde(default)]
    ipv6: Option<bool>,
    /// Allow LAN access.
    #[serde(default)]
    allow_lan: Option<bool>,
    /// Unified delay test.
    #[serde(default)]
    unified_delay: Option<bool>,
    /// DNS rewrite enabled.
    #[serde(default)]
    dns_rewrite_enabled: Option<bool>,
    /// Route STUN UDP (`3478`, `19302`) through the active proxy target in rule
    /// mode so WebRTC probes cannot bypass via domestic STUN servers. Off by default.
    #[serde(default)]
    webrtc_leak_protection: bool,
    /// Theme mode: light, dark, or auto.
    #[serde(default)]
    theme_mode: Option<String>,
    /// App window opacity (0-100).
    #[serde(default)]
    app_opacity: Option<u8>,
    /// Node list scroll mode.
    #[serde(default)]
    node_scroll: Option<bool>,
    /// Failover: auto-switch on consecutive proxy failures.
    #[serde(default)]
    failover_enabled: bool,
    /// Auto-apply network optimizations on startup.
    #[serde(default)]
    network_optim_auto_apply: bool,
    /// Lightweight mode: when `close_to_tray` is also enabled, closing the window
    /// immediately destroys the `WebView` to free memory. Tray click recreates it.
    /// Has no effect when `close_to_tray` is disabled (app exits on close).
    #[serde(default)]
    lightweight_mode: bool,
    /// Silent start: when enabled, the main window stays hidden on launch
    /// (tray icon only). The user can show the window by clicking the tray icon.
    #[serde(default)]
    silent_start: bool,
    /// Encrypt profile YAML files with the machine key.
    /// When enabled, config files are AES-256-GCM encrypted on disk and
    /// cannot be used on another machine. When toggled, existing files are
    /// immediately encrypted/decrypted.
    #[serde(default)]
    encrypt_configs: bool,
    // --- Log persistence settings ---
    /// Persist app events (`emit_error/warn/info`) to disk.
    #[serde(default)]
    log_app_enabled: bool,
    /// Persist mihomo core stdout/stderr to disk.
    #[serde(default)]
    log_core_enabled: bool,
    /// Days to keep log files (both app and core).
    #[serde(default = "default_log_retention_days")]
    log_retention_days: u32,
    /// Max single log file size in MB.
    #[serde(default = "default_log_max_file_mb")]
    log_max_file_mb: u32,
    /// Shell format for copying proxy environment variables.
    /// Values: "bash", "fish", "cmd", "powershell", "nushell".
    #[serde(default = "default_copy_env_format")]
    copy_env_format: String,
    /// Home page mode: "minimal" (default) or "console".
    /// Controls which layout is shown when the user navigates to the home page.
    #[serde(default)]
    home_page_mode: Option<String>,

    /// Settings schema version for automatic migration.
    /// Increment when breaking changes are made to the Settings struct.
    /// On load, if the stored version < `CURRENT_SCHEMA_VERSION`, migration
    /// functions are applied in sequence. Missing field defaults to 0
    /// (pre-migration era), so the first load of an old config triggers
    /// the full migration chain.
    #[serde(default)]
    schema_version: u32,
}

const fn default_log_retention_days() -> u32 {
    3
}
const fn default_log_max_file_mb() -> u32 {
    50
}

// ═══════════════════════════════════════════════════════════════════════════════
//  Settings schema version & automatic migration system
// ═══════════════════════════════════════════════════════════════════════════════

/// Current settings schema version.
///
/// Bump this number whenever a breaking change is made to the `Settings`
/// struct that requires programmatic migration of existing user data.
/// Each bump must be accompanied by a new migration function registered
/// in `migrate_settings`.
const CURRENT_SCHEMA_VERSION: u32 = 2;

#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
enum KernelChannel {
    #[default]
    Pinned,
    Latest,
}

/// Only a missing file permits first-run defaults. Replacing an unreadable
/// policy would silently revoke protection on this and subsequent launches.
fn startup_settings(path: &Path) -> Result<Option<Settings>, &'static str> {
    match fs::symlink_metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Ok(meta) if meta.is_file() => {}
        _ => return Err("Cannot verify settings.json. Restore the settings file before startup."),
    }
    let bytes =
        fs::read(path).map_err(|_io| "Cannot read settings.json. Check file permissions.")?;
    // Deserializing via Value would accept duplicate policy keys (last wins).
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|_parse| "Invalid settings.json. Repair or restore the file before startup.")
}

struct StartupPolicy {
    authoritative: bool,
}

// Tauri creates configured webviews before setup and panics on setup errors.
// Admit the event loop only with a verified policy or a genuine first run.
fn admit_startup(
    path: &Path,
    mut retry: impl FnMut(&'static str) -> bool,
) -> Option<(StartupPolicy, Settings)> {
    let mut repairing = false;
    loop {
        let message = match startup_settings(path) {
            Ok(None) if repairing => {
                "Missing settings.json. Restore the original file before retrying."
            }
            Ok(stored) => {
                let policy = StartupPolicy {
                    authoritative: stored.is_some(),
                };
                let settings = stored.unwrap_or_else(|| Settings {
                    close_to_tray: true,
                    ui_scale: 1.0,
                    log_retention_days: default_log_retention_days(),
                    log_max_file_mb: default_log_max_file_mb(),
                    copy_env_format: default_copy_env_format(),
                    schema_version: CURRENT_SCHEMA_VERSION,
                    ..Default::default()
                });
                return Some((policy, settings));
            }
            Err(message) => message,
        };
        if !retry(message) {
            return None;
        }
        repairing = true;
    }
}

#[cfg(target_os = "linux")]
fn retry_settings(message: &'static str) -> bool {
    use gtk::prelude::{DialogExt as _, GtkWindowExt as _};
    let dialog = gtk::MessageDialog::new(
        None::<&gtk::Window>,
        gtk::DialogFlags::MODAL,
        gtk::MessageType::Error,
        gtk::ButtonsType::None,
        message,
    );
    dialog.set_title("Zephyr");
    dialog.add_button("Exit", gtk::ResponseType::Cancel);
    dialog.add_button("Retry", gtk::ResponseType::Accept);
    let response = dialog.run();
    dialog.close();
    response == gtk::ResponseType::Accept
}

#[cfg(not(target_os = "linux"))]
fn retry_settings(message: &'static str) -> bool {
    rfd::MessageDialog::new()
        .set_title("Zephyr")
        .set_level(rfd::MessageLevel::Error)
        .set_description(format!(
            "{message}\n\nSelect OK to retry, or Cancel to exit."
        ))
        .set_buttons(rfd::MessageButtons::OkCancel)
        .show()
        == rfd::MessageDialogResult::Ok
}

/// Retain the parsed policy in memory even if persisting a migration fails.
pub(crate) fn migrate_settings(mut settings: Settings, settings_file: &Path) -> Settings {
    // Fast path: already up to date
    if settings.schema_version >= CURRENT_SCHEMA_VERSION {
        return settings;
    }

    let start_version = settings.schema_version;

    // Migration v0 → v1: normalize legacy `last_proxy_selection` entries.
    //
    // Before the schema system existed, `last_proxy_selection` values could
    // be either:
    //   - Legacy: plain node name string (e.g., "JP-Tokyo-01")
    //   - v2: JSON string { "group": "...", "node": "..." }
    //
    // This migration wraps any plain-string values into the v2 JSON format.
    // If the value is already valid JSON, it's left untouched.
    if settings.schema_version < 1 {
        let mut migrated_count = 0;
        #[allow(clippy::iter_over_hash_type)]
        for value in settings.last_proxy_selection.values_mut() {
            // Try to parse as JSON object containing "node" — if it succeeds,
            // it's already v2.  We must check for Object specifically because
            // JSON primitives like `1234`, `true`, or `null` would otherwise
            // pass `from_str::<Value>` and skip migration incorrectly.
            if let Ok(serde_json::Value::Object(map)) =
                serde_json::from_str::<serde_json::Value>(value)
            {
                if map.contains_key("node") {
                    continue;
                }
            }
            // Wrap plain string into v2 format
            let v2 = serde_json::json!({
                "group": null,
                "node": value.as_str(),
            });
            *value = v2.to_string();
            migrated_count += 1;
        }
        if migrated_count > 0 {
            eprintln!(
                "[Settings] Migration v0→v1: normalized {migrated_count} legacy proxy selection entries"
            );
        }
        settings.schema_version = 1;
    }

    if settings.schema_version < 2 {
        let before = settings.custom_args.len();
        let descriptor = zephyr_kernel::mihomo::DESCRIPTOR;
        descriptor.remove_legacy_blocked_args(&mut settings.custom_args);
        let removed = before - settings.custom_args.len();
        if removed > 0 {
            eprintln!("[Settings] Migration v1→v2: removed {removed} reserved core argument(s)");
        }
        settings.kernel = zephyr_kernel::KernelSelection::default();
        settings
            .kernel_args
            .entry(zephyr_kernel::KernelKind::Mihomo)
            .and_modify(|args| descriptor.remove_legacy_blocked_args(args))
            .or_insert_with(|| settings.custom_args.clone());
        settings.schema_version = 2;
    }

    // Persist the migrated settings
    settings.schema_version = CURRENT_SCHEMA_VERSION;
    let Ok(json_str) = serde_json::to_string_pretty(&settings) else {
        eprintln!("[Settings] Failed to serialize migrated settings");
        return settings;
    };
    if core_manager::core::secure_io::write_file_secure_atomic(settings_file, &json_str).is_err() {
        // The original settings file was successfully parsed (it is NOT
        // corrupt), so we must NOT rename it away — that would leave the
        // app with no settings.json on the next launch, causing the user
        // to lose all their settings. Just log the error; the in-memory
        // migrated settings are still returned and will be used for this
        // session. The next save_settings call will retry persistence.
        eprintln!("[Settings] Failed to persist migrated settings");
    }

    eprintln!(
        "[Settings] Migration complete: v{start_version} → v{}",
        settings.schema_version
    );

    settings
}

fn default_copy_env_format() -> String {
    if cfg!(target_os = "windows") {
        "powershell".to_owned()
    } else {
        "bash".to_owned()
    }
}

// Existing policies were booleans. In particular, null is not a valid opt-out.
fn disconnect_policy<'de, D: serde::Deserializer<'de>>(value: D) -> Result<Option<bool>, D::Error> {
    bool::deserialize(value).map(Some)
}

impl Settings {
    fn requires_system_guard(&self) -> bool {
        self.protect_during_disconnect.unwrap_or_else(|| {
            cfg!(any(windows, target_os = "macos", target_os = "linux"))
                && self.tun_enabled == Some(true)
        })
    }

    #[cfg(any(windows, target_os = "macos", test))]
    const fn check_tun_outbound(&self) -> bool {
        cfg!(any(windows, target_os = "macos"))
            && !matches!(self.protect_during_disconnect, Some(false))
    }

    fn federation_enabled(&self) -> bool {
        cfg!(any(target_os = "linux", windows, target_os = "macos"))
            && self.node_federation.unwrap_or(true)
    }

    /// Extract global preferences for runtime config injection.
    ///
    /// Hosted device access is granted only by a prepared handoff. Neither
    /// a profile nor a saved preference can authorize an ordinary launch.
    pub fn to_global_prefs(&self) -> crate::core_manager::core::core_process::GlobalPreferences {
        #[cfg(any(windows, target_os = "macos"))]
        let tun_enabled = Some(false);
        #[cfg(not(any(windows, target_os = "macos")))]
        let tun_enabled = self.tun_enabled;
        crate::core_manager::core::core_process::GlobalPreferences {
            mode: self.mode.clone(),
            tun_enabled,
            mixed_port: self.mixed_port,
            socks_port: self.socks_port,
            http_port: self.http_port,
            ipv6: self.ipv6,
            allow_lan: self.allow_lan,
            unified_delay: self.unified_delay,
            webrtc_leak_protection: self.webrtc_leak_protection,
            #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
            node_federation: self.federation_enabled(),
        }
    }
}

pub(crate) struct SettingsState(pub(crate) Arc<Mutex<Settings>>);

/// Flag to signal that the user explicitly requested exit (tray "Quit" or
/// close button with `close_to_tray` disabled). Prevents `ExitRequested`
/// from blocking the shutdown.
pub(crate) struct ExplicitExitFlag(pub(crate) Arc<std::sync::atomic::AtomicBool>);

/// Follow-up action returned by [`WindowLifecycleState::finish_reconstruct`] when
/// `ReconstructGateGuard` releases the reconstruction gate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReconstructFinishAction {
    None,
    /// A Show click arrived after the UI-thread build already checked `take_pending_show`.
    ShowWindow,
    /// Either teardown timed out while `WindowEvent::Destroyed` already removed
    /// `"main"`, OR the newly built replacement window already reported a fatal
    /// crash before the gate dropped — schedule recreation immediately.
    RecreateNow {
        show_after: bool,
        failed_generation: Option<u64>,
    },
    /// The newly built replacement window was closed/destroyed before the gate
    /// dropped, so `WindowEvent::Destroyed` deferred normal teardown cleanup;
    /// invalidate heartbeat and restore DNS if `"main"` is still absent.
    CleanupAfterDestroyedReplacement,
}

/// Follow-up action returned by [`WindowLifecycleState::on_main_window_destroyed`]
/// when `WindowEvent::Destroyed` observes `"main"` removed from the registry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DestroyOutcome {
    /// A reconstruction task owns teardown; destruction was recorded for it.
    HandledByActiveReconstruct,
    /// A coalesced Show click or timed-out recovery is waiting for `"main"` to be
    /// recreated once teardown completes.
    Recreate { show_after: bool },
    /// Normal teardown (e.g. lightweight-mode close without a concurrent Show click).
    NormalTeardown,
}

/// Synchronized main-window lifecycle flags coordinated under a single short-lived
/// mutex (held for nanoseconds, never across `.await` or native window calls).
///
/// Grouping these flags eliminates multi-atomic interleaving races between:
/// - background hidden crash recovery (`show_after = false`) vs concurrent tray clicks
/// - reconstruction gate acquire/release vs show coalescing
/// - lightweight-mode `window.destroy()` teardown vs concurrent tray clicks
/// - timed-out teardowns vs late `WindowEvent::Destroyed` arrival
#[derive(Debug, Default)]
pub(crate) struct WindowLifecycleState {
    /// `true` while an async main-window reconstruction task is in flight.
    pub reconstructing: bool,
    /// `true` while a lightweight-mode `window.destroy()` teardown is in flight
    /// (between `CloseRequested` calling `window.destroy()` and `WindowEvent::Destroyed`).
    pub lightweight_destroying: bool,
    /// Monotonic token identifying the current lightweight-mode teardown so a
    /// timed-out teardown watchdog from an older close never clears a newer one.
    pub lightweight_destroy_seq: u64,
    /// Coalesces user "show window" clicks that arrive while reconstruction or
    /// lightweight-mode teardown is in flight.
    pub pending_show_after_recreate: bool,
    /// Recorded when `WindowEvent::Destroyed` removes `"main"` while `reconstructing`
    /// is still `true`, so a teardown timeout that raced the final destroy event
    /// still fulfills the pending rebuild immediately on gate release.
    pub destroyed_during_reconstruct: bool,
    /// Preserves pending rebuild intent (`Some(show_after)`) when
    /// `destroy_main_window_and_wait` timed out while the old window was still
    /// registered. Unlike `lightweight_destroying`, this does NOT block subsequent
    /// user clicks; it is inherited by any new reconstruction and fulfilled if
    /// `WindowEvent::Destroyed` arrives later.
    pub late_destroy_recreate: Option<bool>,
    /// Set to `true` only when background crash recovery recreates a window
    /// that was hidden-to-tray (`show_after == false`) and no user show click
    /// has arrived since. Consumed once by the recreated page's startup
    /// `show_main_window(from_startup = true)` call.
    pub suppress_startup_auto_show: bool,
    /// Records `(failed_generation, show_after)` when a generation-tagged
    /// recovery request arrives while another reconstruction still holds the
    /// gate. On gate release, if `current_generation == Some(failed_generation)`,
    /// the newly built replacement itself crashed before the gate dropped and
    /// must be recreated immediately; older generations are cleanly discarded.
    pub pending_failed_generation: Option<(u64, bool)>,
}

impl WindowLifecycleState {
    /// Atomically try to start a reconstruction, or coalesce `show_after = true`
    /// (and any generation-tagged failure) into an already-running reconstruction.
    ///
    /// Returns `true` if the caller owns the reconstruction gate; `false` if
    /// another reconstruction is already in progress.
    pub(crate) const fn try_begin_reconstruct(
        &mut self,
        show_after: bool,
        failed_generation: Option<u64>,
    ) -> bool {
        if self.reconstructing {
            if show_after {
                self.pending_show_after_recreate = true;
                self.suppress_startup_auto_show = false;
            }
            if let Some(gen) = failed_generation {
                self.pending_failed_generation = match self.pending_failed_generation {
                    Some((prev_gen, prev_show)) if prev_gen == gen => {
                        Some((gen, prev_show || show_after))
                    }
                    Some((prev_gen, prev_show)) if prev_gen > gen => Some((prev_gen, prev_show)),
                    _ => Some((gen, show_after)),
                };
            }
            return false;
        }
        let inherited_show = matches!(self.late_destroy_recreate, Some(true));
        self.late_destroy_recreate = None;
        self.pending_failed_generation = None;
        self.reconstructing = true;
        self.lightweight_destroying = false;
        self.destroyed_during_reconstruct = false;
        self.pending_show_after_recreate |= show_after || inherited_show;
        self.suppress_startup_auto_show = !self.pending_show_after_recreate;
        true
    }

    /// Record user intent to show `"main"` if a reconstruction or lightweight-mode
    /// teardown is currently in flight. Returns `true` when coalesced (caller
    /// should return immediately and let the active transition surface/recreate).
    ///
    /// If a prior hidden recovery timed out (`late_destroy_recreate == Some(false)`),
    /// upgrades it to `Some(true)` so a delayed `WindowEvent::Destroyed` cannot
    /// recreate `"main"` hidden and drop the user's Show click.
    pub(crate) const fn coalesce_show_if_busy(&mut self) -> bool {
        if self.reconstructing || self.lightweight_destroying {
            self.pending_show_after_recreate = true;
            self.suppress_startup_auto_show = false;
            true
        } else {
            if matches!(self.late_destroy_recreate, Some(false)) {
                self.late_destroy_recreate = Some(true);
            }
            false
        }
    }

    /// Mark that lightweight-mode `CloseRequested` has started tearing down `"main"`,
    /// returning a monotonic token for its bounded teardown watchdog.
    pub(crate) const fn begin_lightweight_destroy(&mut self) -> u64 {
        self.lightweight_destroying = true;
        self.lightweight_destroy_seq = self.lightweight_destroy_seq.wrapping_add(1);
        self.lightweight_destroy_seq
    }

    /// Complete a synchronous `window.destroy()` failure in lightweight mode.
    /// Returns `true` if a user Show click was coalesced during the attempt.
    pub(crate) const fn abort_lightweight_destroy(&mut self) -> bool {
        self.lightweight_destroying = false;
        if !self.reconstructing && self.pending_show_after_recreate {
            self.pending_show_after_recreate = false;
            self.suppress_startup_auto_show = false;
            true
        } else {
            false
        }
    }

    /// Bounded fallback invoked if lightweight-mode `window.destroy()` does not
    /// complete within 2.5 s so `lightweight_destroying` can never swallow future
    /// tray/shortcut Show clicks permanently.
    ///
    /// Returns `true` if a user Show click was coalesced while waiting (the caller
    /// should immediately invoke `show_or_recreate_main_window` if `"main"` is gone,
    /// or let `late_destroy_recreate = Some(true)` fulfill it on late destroy).
    pub(crate) const fn timeout_lightweight_destroy(
        &mut self,
        seq: u64,
        main_absent: bool,
    ) -> bool {
        if !self.lightweight_destroying || self.lightweight_destroy_seq != seq {
            return false;
        }
        self.lightweight_destroying = false;
        if self.reconstructing {
            return false;
        }
        let had_show = self.pending_show_after_recreate;
        self.pending_show_after_recreate = false;
        self.suppress_startup_auto_show = false;
        if had_show && !main_absent {
            self.late_destroy_recreate = Some(true);
        }
        had_show
    }

    /// Handle `WindowEvent::Destroyed` once `"main"` is absent from the registry.
    pub(crate) const fn on_main_window_destroyed(&mut self) -> DestroyOutcome {
        let lightweight = self.lightweight_destroying;
        self.lightweight_destroying = false;
        if self.reconstructing {
            self.destroyed_during_reconstruct = true;
            return DestroyOutcome::HandledByActiveReconstruct;
        }
        let late = self.late_destroy_recreate;
        self.late_destroy_recreate = None;
        if lightweight && self.pending_show_after_recreate {
            self.pending_show_after_recreate = false;
            self.suppress_startup_auto_show = false;
            DestroyOutcome::Recreate { show_after: true }
        } else if let Some(show_after) = late {
            let should_show = show_after || self.pending_show_after_recreate;
            self.pending_show_after_recreate = false;
            self.suppress_startup_auto_show = false;
            DestroyOutcome::Recreate {
                show_after: should_show,
            }
        } else {
            DestroyOutcome::NormalTeardown
        }
    }

    /// Consume any pending show intent right after `"main"` is ready on the UI thread.
    pub(crate) const fn take_pending_show(&mut self) -> bool {
        let should_show = self.pending_show_after_recreate;
        self.pending_show_after_recreate = false;
        if should_show {
            self.suppress_startup_auto_show = false;
        }
        should_show
    }

    /// Release the reconstruction gate when `ReconstructGateGuard` drops.
    ///
    /// - When `recreation_ready == true`:
    ///   - If a generation-tagged failure arrived for the *current* replacement
    ///     generation before gate release, returns `RecreateNow` for that generation.
    ///   - Else if a Show click arrived after `take_pending_show`, returns `ShowWindow`.
    ///   - Else if the replacement was closed before gate release (`destroyed_during_reconstruct`),
    ///     returns `CleanupAfterDestroyedReplacement`.
    /// - When `teardown_timed_out == true`, if `"main"` already disappeared before
    ///   gate release (`destroyed_during_reconstruct`), returns `RecreateNow`;
    ///   otherwise preserves `late_destroy_recreate = Some(show_after)` so a late
    ///   `WindowEvent::Destroyed` completes the rebuild (hidden or shown).
    /// - Ordinary build failures return `None` without triggering retry loops.
    pub(crate) const fn finish_reconstruct(
        &mut self,
        recreation_ready: bool,
        teardown_timed_out: bool,
        current_generation: Option<u64>,
    ) -> ReconstructFinishAction {
        self.reconstructing = false;
        let destroyed_meanwhile = self.destroyed_during_reconstruct;
        self.destroyed_during_reconstruct = false;
        let pending_failed = self.pending_failed_generation;
        self.pending_failed_generation = None;

        if recreation_ready {
            let should_show = self.pending_show_after_recreate;
            self.pending_show_after_recreate = false;
            if let (Some((failed_gen, failed_show)), Some(cur_gen)) =
                (pending_failed, current_generation)
            {
                if failed_gen == cur_gen {
                    self.suppress_startup_auto_show = false;
                    return ReconstructFinishAction::RecreateNow {
                        show_after: should_show || failed_show,
                        failed_generation: Some(failed_gen),
                    };
                }
            }
            if should_show {
                self.suppress_startup_auto_show = false;
                ReconstructFinishAction::ShowWindow
            } else if destroyed_meanwhile {
                self.suppress_startup_auto_show = false;
                ReconstructFinishAction::CleanupAfterDestroyedReplacement
            } else {
                ReconstructFinishAction::None
            }
        } else if teardown_timed_out {
            let show_after = self.pending_show_after_recreate;
            self.pending_show_after_recreate = false;
            self.suppress_startup_auto_show = false;
            if destroyed_meanwhile {
                ReconstructFinishAction::RecreateNow {
                    show_after,
                    failed_generation: None,
                }
            } else {
                self.late_destroy_recreate = Some(show_after);
                ReconstructFinishAction::None
            }
        } else {
            self.pending_show_after_recreate = false;
            self.suppress_startup_auto_show = false;
            ReconstructFinishAction::None
        }
    }

    pub(crate) const fn clear_startup_auto_show_suppression(&mut self) {
        self.suppress_startup_auto_show = false;
    }

    pub(crate) const fn consume_startup_auto_show_suppression(&mut self) -> bool {
        let suppressed = self.suppress_startup_auto_show;
        self.suppress_startup_auto_show = false;
        suppressed
    }
}

/// Tracks webview liveness via a heartbeat from the frontend (Layer 2) and
/// coordinates main-window teardown/reconstruction transitions.
pub(crate) struct WebviewHealth {
    /// Monotonic-millis timestamp of the last heartbeat from the frontend.
    /// Updated atomically — no mutex, no allocation, nanosecond-level cost.
    ///
    /// Sentinel: `i64::MIN` means "explicitly invalidated" (written only by
    /// `invalidate_heartbeat()` after window destroy or crash). The initial value is
    /// `monotonic_ms()` (app startup time, always ≥ 1), so the cold-start
    /// window before the first frontend heartbeat arrives is not mistaken for
    /// a dead webview.
    pub last_heartbeat_ms: AtomicI64,
    /// Atomically synchronized reconstruction / teardown / show-coalescing state.
    pub lifecycle: Mutex<WindowLifecycleState>,
    /// Prevents concurrent Windows pre-show OS health probes from stacking on
    /// rapid tray double-clicks or `single_instance` wakeups.
    #[cfg(target_os = "windows")]
    pub show_probe_in_flight: std::sync::atomic::AtomicBool,
    /// Signaled by `WindowEvent::Destroyed` when `"main"` is removed from Tauri's
    /// window registry, allowing async recreation to wait deterministically instead
    /// of racing `window.destroy()` against `WebviewWindowBuilder::new(app, "main", ...)`.
    pub destroy_notify: std::sync::Arc<tokio::sync::Notify>,
}

impl WebviewHealth {
    pub(crate) fn lock_lifecycle(&self) -> std::sync::MutexGuard<'_, WindowLifecycleState> {
        self.lifecycle
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl Default for WebviewHealth {
    fn default() -> Self {
        Self {
            // Initialise to app-startup time so the cold-start window
            // (before the first heartbeat arrives) is not falsely judged dead.
            last_heartbeat_ms: AtomicI64::new(monotonic_ms()),
            lifecycle: Mutex::new(WindowLifecycleState::default()),
            #[cfg(target_os = "windows")]
            show_probe_in_flight: std::sync::atomic::AtomicBool::new(false),
            destroy_notify: std::sync::Arc::new(tokio::sync::Notify::new()),
        }
    }
}

/// Heartbeat send interval (frontend side): 15 seconds.
///
/// Deliberately lazy — Layer 1 handles instant recovery, so the heartbeat
/// only needs to catch the rare case where Layer 1 is absent or fails.
/// At 15 s, that's ~5 760 IPC calls/day — negligible.
pub(crate) const HEARTBEAT_INTERVAL_SECS: u64 = 15;

/// Consecutive missed heartbeats before declaring the webview dead.
///
/// 3 × 15 s = 45 s worst-case detection latency. Tolerates one or two
/// transient IPC hiccups without false-positive recreation.
pub(crate) const HEARTBEAT_MISSED_THRESHOLD: u64 = 3;

/// Effective timeout: `HEARTBEAT_INTERVAL_SECS * HEARTBEAT_MISSED_THRESHOLD`.
pub(crate) const HEARTBEAT_TIMEOUT_SECS: u64 = HEARTBEAT_INTERVAL_SECS * HEARTBEAT_MISSED_THRESHOLD;

/// Monotonic milliseconds since application startup.
///
/// Uses `Instant` (monotonic clock) instead of `SystemTime` to be immune
/// to system clock adjustments (NTP sync, timezone changes, manual resets,
/// CMOS battery failure). This is critical because `SystemTime` jumping
/// backward could make `monotonic_ms()` return `0` — the sentinel for
/// "invalidated heartbeat" — triggering an infinite window recreation loop.
///
/// The returned value is always ≥ 1 (never `0`, the sentinel).
pub(crate) fn monotonic_ms() -> i64 {
    static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    let startup = *START.get_or_init(Instant::now);
    let millis = Instant::now()
        .saturating_duration_since(startup)
        .as_millis();
    i64::try_from(millis).unwrap_or(i64::MAX).max(1)
}

/// Atomically update the heartbeat timestamp.
pub(crate) fn touch_heartbeat(app: &tauri::AppHandle) {
    if let Some(health) = app.try_state::<WebviewHealth>() {
        health
            .last_heartbeat_ms
            .store(monotonic_ms(), Ordering::Relaxed);
    }
}

/// Mark the heartbeat as stale (e.g. after window destroy or `WebView2` crash).
///
/// This is the **only** place that writes `i64::MIN` — the sentinel for
/// "explicitly invalidated". `is_webview_alive` checks `last == i64::MIN`
/// **before** any other logic (including the hidden-window shortcut), so
/// the window is guaranteed to be recreated on the next show attempt or
/// crash recovery path.
///
/// Called from:
/// - `webview_recovery::handle_process_failed` (before `recreate_window`)
/// - `WindowEvent::Destroyed` handler (when the main window is gone)
///
/// `i64::MIN` is used instead of `0` to avoid a collision with the 10s
/// grace period calculation (`monotonic_ms() - 35_000`) which could
/// theoretically be `0` exactly 35s after startup.
pub(crate) fn invalidate_heartbeat(app: &tauri::AppHandle) {
    if let Some(health) = app.try_state::<WebviewHealth>() {
        health.last_heartbeat_ms.store(i64::MIN, Ordering::Relaxed);
    }
}

/// Pure atomic check for whether the heartbeat has been explicitly invalidated
/// (`i64::MIN`). Safe to call from background watchdog threads because it never
/// queries Tauri windows or blocks on the main UI event loop.
#[cfg(target_os = "windows")]
#[must_use]
pub(crate) fn is_heartbeat_invalidated(app: &tauri::AppHandle) -> bool {
    app.try_state::<WebviewHealth>()
        .is_some_and(|health| health.last_heartbeat_ms.load(Ordering::Relaxed) == i64::MIN)
}

/// Reset the heartbeat to a grace-period value.
///
/// When a hidden window is surfaced (tray click, single-instance, etc.),
/// the browser engine was throttling JS timers while hidden, so the
/// heartbeat timestamp may be stale.  This function sets the heartbeat to
/// a value that is stale but within the grace window, so `is_webview_alive()`
/// returns `true` for `grace_ms` milliseconds — giving the frontend time to
/// resume heartbeating before Layer 2 considers the webview dead.
pub(crate) fn reset_heartbeat_grace(app: &tauri::AppHandle) {
    if let Some(health) = app.try_state::<WebviewHealth>() {
        let timeout_ms = i64::try_from(HEARTBEAT_TIMEOUT_SECS)
            .ok()
            .and_then(|t| t.checked_mul(1000))
            .unwrap_or(45_000);
        let grace_ms = 20_000;
        health
            .last_heartbeat_ms
            .store(monotonic_ms() - timeout_ms + grace_ms, Ordering::Relaxed);
    }
}

/// Returns `true` when an async main-window reconstruction is currently in flight.
#[cfg(target_os = "windows")]
#[must_use]
pub(crate) fn is_reconstructing(app: &tauri::AppHandle) -> bool {
    app.try_state::<WebviewHealth>()
        .is_some_and(|health| health.lock_lifecycle().reconstructing)
}

/// Wake any async window reconstruction waiting for the old `"main"` window to
/// finish tearing down after `window.destroy()`.
pub(crate) fn notify_main_window_destroyed(app: &tauri::AppHandle) {
    if let Some(health) = app.try_state::<WebviewHealth>() {
        health.destroy_notify.notify_waiters();
    }
}

/// RAII guard that atomically releases `WindowLifecycleState::reconstructing` on
/// drop and drains any show click that arrived after the UI-thread build checked
/// `take_pending_show`.
struct ReconstructGateGuard {
    app: tauri::AppHandle,
    recreation_ready: bool,
    teardown_timed_out: bool,
    build_timed_out: bool,
}

impl Drop for ReconstructGateGuard {
    fn drop(&mut self) {
        #[cfg(target_os = "windows")]
        let current_gen = webview_recovery::current_generation();
        #[cfg(not(target_os = "windows"))]
        let current_gen = None;

        let action =
            self.app
                .try_state::<WebviewHealth>()
                .map_or(ReconstructFinishAction::None, |health| {
                    if self.build_timed_out {
                        // Drop the gate but retain the queued show and hidden-startup
                        // intent for the delayed native callback or next tray click.
                        health.lock_lifecycle().reconstructing = false;
                        return ReconstructFinishAction::None;
                    }
                    health.lock_lifecycle().finish_reconstruct(
                        self.recreation_ready,
                        self.teardown_timed_out,
                        current_gen,
                    )
                });
        match action {
            ReconstructFinishAction::None => {}
            ReconstructFinishAction::ShowWindow => show_or_recreate_main_window(&self.app),
            ReconstructFinishAction::RecreateNow {
                show_after,
                failed_generation,
            } => {
                #[cfg(target_os = "windows")]
                schedule_main_window_recreation_for_failed_generation(
                    &self.app,
                    show_after,
                    failed_generation,
                );
                #[cfg(not(target_os = "windows"))]
                {
                    let _ = failed_generation;
                    schedule_main_window_recreation(&self.app, show_after);
                }
            }
            ReconstructFinishAction::CleanupAfterDestroyedReplacement => {
                if self.app.get_webview_window("main").is_none() {
                    invalidate_heartbeat(&self.app);
                    crate::prism::spawn_runtime_dns_restore(&self.app);
                }
            }
        }
    }
}

/// RAII guard that releases `WebviewHealth::show_probe_in_flight` on drop.
#[cfg(target_os = "windows")]
struct ShowProbeGuard {
    app: tauri::AppHandle,
}

#[cfg(target_os = "windows")]
impl Drop for ShowProbeGuard {
    fn drop(&mut self) {
        if let Some(health) = self.app.try_state::<WebviewHealth>() {
            health.show_probe_in_flight.store(false, Ordering::Release);
        }
    }
}

/// Check whether the webview is alive based on the last heartbeat timestamp
/// (and on Windows, whether OS-level probing has already flagged the browser
/// process as dead/suspended/hung).
///
/// Returns `false` if the heartbeat has been explicitly invalidated via
/// [`invalidate_heartbeat`] (sentinel `i64::MIN`) or if Windows OS probing
/// flagged the browser unhealthy — even if the window is currently hidden.
///
/// Otherwise returns `true` if the window is currently hidden (browser engine
/// throttles JS timers when hidden, so the JS heartbeat naturally stops),
/// if the heartbeat is recent (< `HEARTBEAT_TIMEOUT_SECS`), or if the health
/// state is not yet registered.
pub(crate) fn is_webview_alive(app: &tauri::AppHandle) -> bool {
    #[cfg(target_os = "windows")]
    {
        is_webview_alive_windows(app, true)
    }
    #[cfg(not(target_os = "windows"))]
    {
        is_webview_alive_non_windows(app)
    }
}

/// Non-blocking Windows liveness check for background Tokio tasks.
///
/// Uses only atomics and the Win32 `IsWindowVisible` query on the tracked HWND —
/// never falls back to `window.is_visible()`, which dispatches synchronously onto
/// Tauri's main UI event loop and could deadlock if the UI thread is hung.
#[cfg(target_os = "windows")]
fn is_webview_alive_nonblocking(app: &tauri::AppHandle) -> bool {
    is_webview_alive_windows(app, false)
}

#[cfg(target_os = "windows")]
fn is_webview_alive_windows(app: &tauri::AppHandle, allow_ui_visibility_fallback: bool) -> bool {
    let Some(health) = app.try_state::<WebviewHealth>() else {
        return true;
    };
    let last = health.last_heartbeat_ms.load(Ordering::Relaxed);
    if last == i64::MIN || webview_recovery::is_browser_known_unhealthy() {
        return false;
    }
    if let Some(visible) = webview_recovery::is_tracked_main_window_visible() {
        if !visible {
            return true;
        }
    } else if allow_ui_visibility_fallback {
        if let Some(window) = app.get_webview_window("main") {
            if !window.is_visible().unwrap_or(true) {
                return true;
            }
        }
    }
    heartbeat_within_timeout(last)
}

#[cfg(not(target_os = "windows"))]
fn is_webview_alive_non_windows(app: &tauri::AppHandle) -> bool {
    let Some(health) = app.try_state::<WebviewHealth>() else {
        return true;
    };
    let last = health.last_heartbeat_ms.load(Ordering::Relaxed);
    if last == i64::MIN {
        return false;
    }
    if let Some(window) = app.get_webview_window("main") {
        if !window.is_visible().unwrap_or(true) {
            return true;
        }
    }
    heartbeat_within_timeout(last)
}

fn heartbeat_within_timeout(last: i64) -> bool {
    let elapsed_ms = monotonic_ms() - last;
    let timeout_ms = i64::try_from(HEARTBEAT_TIMEOUT_SECS)
        .ok()
        .and_then(|t| t.checked_mul(1000))
        .unwrap_or(i64::MAX);
    elapsed_ms < timeout_ms
}

/// Surface an existing healthy main window (unminimize, show, focus, update hold, grace period).
fn surface_main_window(app: &tauri::AppHandle, window: &tauri::WebviewWindow) {
    if let Some(health) = app.try_state::<WebviewHealth>() {
        health
            .lock_lifecycle()
            .clear_startup_auto_show_suppression();
    }
    let was_visible = window.is_visible().unwrap_or(true);
    let _ = window.unminimize();
    let shown = window.show().is_ok();
    let _ = window.set_focus();
    // Shown again, focused or not: a close the update hold turned
    // into a hide no longer stands. Still hidden (show failed), it
    // does, and the page is released when the hold ends.
    if shown {
        updater::window_reopened();
    }
    // Only apply the grace period when the window was previously
    // hidden — if it was already visible, the heartbeat is current and
    // artificially aging it could cause false-positive recreation.
    if !was_visible {
        reset_heartbeat_grace(app);
    }
}

/// Record user intent to show the main window if an async reconstruction or
/// lightweight-mode teardown is currently running. Returns `true` if coalesced;
/// returns `false` if no transition is active and the caller should proceed normally.
fn coalesce_show_if_reconstructing(app: &tauri::AppHandle) -> bool {
    app.try_state::<WebviewHealth>()
        .is_some_and(|health| health.lock_lifecycle().coalesce_show_if_busy())
}

/// Show or recreate the main window, detecting dead or frozen webviews.
///
/// Unified entry point for all "show window" paths:
/// - `show_main_window` command (called from frontend / global shortcut)
/// - Tray icon left-click / menu "Show"
/// - Single-instance plugin (second launch)
///
/// ## Windows deadlock prevention
/// On Windows, calling `window.show()` or `window.set_focus()` synchronously
/// while the embedded `msedgewebview2.exe` browser process is stuck suspended
/// (e.g. `SuspendCount > 0` after `crashpad-handler` OOM) deadlocks the host
/// main UI thread inside `win32k` (`NtUserShowWindow` / `NtUserSetForegroundWindow`)
/// forever. Therefore, on Windows this function always runs a bounded OS-level
/// browser health probe off the main thread BEFORE touching `show()` / `set_focus()`,
/// and also avoids synchronous `WM_COPYDATA` re-entrancy from `single_instance`.
pub(crate) fn show_or_recreate_main_window(app: &tauri::AppHandle) {
    if coalesce_show_if_reconstructing(app) {
        return;
    }

    // Fast shortcut when there is no main window at all (e.g. lightweight mode):
    // no existing window to probe or destroy — schedule immediate creation.
    if app.get_webview_window("main").is_none() {
        schedule_main_window_recreation(app, true);
        return;
    }

    #[cfg(target_os = "windows")]
    {
        if let Some(health) = app.try_state::<WebviewHealth>() {
            if health
                .show_probe_in_flight
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
                .is_err()
            {
                return;
            }
        }

        let app_handle = app.clone();
        tauri::async_runtime::spawn(async move {
            let probe_guard = ShowProbeGuard {
                app: app_handle.clone(),
            };

            if coalesce_show_if_reconstructing(&app_handle) {
                return;
            }
            if app_handle.get_webview_window("main").is_none() {
                schedule_main_window_recreation(&app_handle, true);
                return;
            }

            // Probe WebView2 browser health off the main UI thread so a suspended
            // or hung `msedgewebview2.exe` can never deadlock our main thread.
            let (probe_gen, os_health) = tokio::task::spawn_blocking(|| {
                webview_recovery::probe_browser_health(webview_recovery::PRE_SHOW_PROBE_TIMEOUT_MS)
            })
            .await
            .unwrap_or((None, webview_recovery::WebviewOsHealth::Unknown));

            let confirmed_unhealthy = os_health.is_unhealthy()
                && if let Some(generation) = probe_gen {
                    webview_recovery::mark_generation_unhealthy_and_invalidate_heartbeat(
                        &app_handle,
                        generation,
                    )
                } else {
                    invalidate_heartbeat(&app_handle);
                    true
                };
            if confirmed_unhealthy {
                emit_warn!(
                    System,
                    SYS_WEBVIEW_BROWSER_FROZEN,
                    "Pre-show OS probe detected unhealthy WebView2 browser ({os_health:?}) — skipping show() and recreating window"
                );
                schedule_main_window_recreation_with_zombie(
                    &app_handle,
                    true,
                    os_health.zombie_target_to_terminate(),
                    probe_gen,
                );
                return;
            }

            if !is_webview_alive_nonblocking(&app_handle) {
                emit_info!(
                    System,
                    SYS_HEARTBEAT_STALE,
                    "Webview heartbeat stale — recreating window"
                );
                schedule_main_window_recreation(&app_handle, true);
                return;
            }

            let app_ui = app_handle.clone();
            let _ = app_handle.run_on_main_thread(move || {
                if coalesce_show_if_reconstructing(&app_ui) {
                    return;
                }
                // Confirm the replacement window was not swapped in after our probe:
                // never call synchronous `show()` / `set_focus()` on an unprobed
                // newer generation.
                if webview_recovery::current_generation() != probe_gen {
                    drop(probe_guard);
                    show_or_recreate_main_window(&app_ui);
                    return;
                }
                if let Some(window) = app_ui.get_webview_window("main") {
                    if is_webview_alive(&app_ui) {
                        surface_main_window(&app_ui, &window);
                        return;
                    }
                }
                drop(probe_guard);
                schedule_main_window_recreation(&app_ui, true);
            });
        });
    }

    #[cfg(not(target_os = "windows"))]
    {
        if let Some(window) = app.get_webview_window("main") {
            if is_webview_alive(app) {
                surface_main_window(app, &window);
                return;
            }
        }
        emit_info!(
            System,
            SYS_HEARTBEAT_STALE,
            "Webview heartbeat stale — recreating window"
        );
        schedule_main_window_recreation(app, true);
    }
}

/// Schedule async destruction and recreation of the main window while preserving
/// its current visibility (hidden-to-tray crashes stay hidden; visible crashes
/// resurface), tagging `failed_generation` so a fresh heartbeat from that same
/// failing generation cannot cancel the forced rebuild.
#[cfg(target_os = "windows")]
pub(crate) fn schedule_main_window_recreation_preserving_visibility_for_generation(
    app: &tauri::AppHandle,
    failed_generation: Option<u64>,
) {
    // Capture visibility *before* destroying the old window so crash recovery
    // respects the hidden-to-tray state.
    let was_visible = webview_recovery::is_tracked_main_window_visible().unwrap_or_else(|| {
        app.get_webview_window("main")
            .is_some_and(|w| w.is_visible().unwrap_or(true))
    });
    schedule_main_window_recreation_impl(app, was_visible, None, failed_generation);
}

/// Schedule async destruction and recreation of a specific failed Windows
/// generation with explicit target visibility.
#[cfg(target_os = "windows")]
pub(crate) fn schedule_main_window_recreation_for_failed_generation(
    app: &tauri::AppHandle,
    show_after: bool,
    failed_generation: Option<u64>,
) {
    schedule_main_window_recreation_impl(app, show_after, None, failed_generation);
}

/// Schedule async destruction and recreation of the main window.
pub(crate) fn schedule_main_window_recreation(app: &tauri::AppHandle, show_after: bool) {
    #[cfg(target_os = "windows")]
    schedule_main_window_recreation_with_zombie(app, show_after, None, None);

    #[cfg(not(target_os = "windows"))]
    schedule_main_window_recreation_impl(app, show_after);
}

#[cfg(target_os = "windows")]
fn schedule_main_window_recreation_with_zombie(
    app: &tauri::AppHandle,
    show_after: bool,
    zombie_browser: Option<webview_recovery::ZombieBrowserTarget>,
    failed_generation: Option<u64>,
) {
    schedule_main_window_recreation_impl(app, show_after, zombie_browser, failed_generation);
}

/// Destroy any existing zombie `"main"` window asynchronously, wait for Tauri's
/// `WindowEvent::Destroyed` teardown so `"main"` is actually removed from the
/// registry, and then build a fresh `"main"` window on the main thread.
///
/// Fixing the `window.destroy()` → `build("main")` race guarantees recreation
/// never fails with `a webview with label 'main' already exists`.
fn schedule_main_window_recreation_impl(
    app: &tauri::AppHandle,
    show_after: bool,
    #[cfg(target_os = "windows")] zombie_browser: Option<webview_recovery::ZombieBrowserTarget>,
    #[cfg(target_os = "windows")] failed_generation: Option<u64>,
) {
    #[cfg(target_os = "windows")]
    let requested_failed_gen = failed_generation;
    #[cfg(not(target_os = "windows"))]
    let requested_failed_gen = None;

    let acquired = app.try_state::<WebviewHealth>().is_none_or(|health| {
        health
            .lock_lifecycle()
            .try_begin_reconstruct(show_after, requested_failed_gen)
    });
    if !acquired {
        emit_info!(
            System,
            SYS_RECONSTRUCTION_SKIPPED,
            "Reconstruction already in progress — skipping"
        );
        return;
    }

    let app_handle = app.clone();
    tauri::async_runtime::spawn(async move {
        let mut gate = ReconstructGateGuard {
            app: app_handle.clone(),
            recreation_ready: false,
            teardown_timed_out: false,
            build_timed_out: false,
        };

        // Double-check: another path may have already recreated a healthy replacement.
        // When `failed_generation` is specified (e.g. GPU/render crash-loop escalation),
        // never cancel the forced rebuild merely because that SAME failing window
        // generation emitted a fresh heartbeat before this task ran.
        #[cfg(target_os = "windows")]
        let already_replaced = failed_generation
            .is_none_or(|failed_gen| webview_recovery::current_generation() != Some(failed_gen));
        #[cfg(not(target_os = "windows"))]
        let already_replaced = true;

        #[cfg(target_os = "windows")]
        let alive_now = is_webview_alive_nonblocking(&app_handle);
        #[cfg(not(target_os = "windows"))]
        let alive_now = is_webview_alive(&app_handle);

        if already_replaced && app_handle.get_webview_window("main").is_some() && alive_now {
            // Keep `pending_show_after_recreate` intact so `ReconstructGateGuard::drop`
            // releases the gate and routes any pending show through
            // `show_or_recreate_main_window`, re-running the guarded pre-show check.
            gate.recreation_ready = true;
            emit_info!(
                System,
                SYS_RECONSTRUCTION_SKIPPED,
                "Window already recreated and alive — skipping"
            );
            return;
        }

        // On Windows, resolve and terminate any confirmed zombie WebView2 browser
        // BEFORE calling `window.destroy()` — even on recovery paths (e.g. stale
        // heartbeat / GPU crash loop) that did not supply a pre-probed target.
        // Otherwise `DestroyWindow` can hang on a suspended child HWND and the
        // zombie would continue holding `EBWebView\lockfile`.
        #[cfg(target_os = "windows")]
        if !terminate_zombie_browser_before_destroy(&app_handle, zombie_browser).await {
            gate.teardown_timed_out = true;
            emit_warn!(
                System,
                SYS_WINDOW_RECREATE_FAILED,
                "Zombie WebView2 browser remained alive after termination retry — deferring main window teardown"
            );
            let retry_gen = failed_generation.or_else(webview_recovery::current_generation);
            spawn_deferred_zombie_teardown_retry(&app_handle, retry_gen);
            return;
        }

        // Cancel in-flight diagnostics and confirm the old `"main"` window is
        // actually gone before attempting to build its replacement.
        if app_handle.get_webview_window("main").is_some() {
            speed_test::speed_test_cancel(None);
            speed_test::lookup_exit_ip_cancel();
            if let Err(err) = destroy_main_window_and_wait(&app_handle).await {
                gate.teardown_timed_out = true;
                emit_error!(
                    System,
                    SYS_WINDOW_RECREATE_FAILED,
                    "Failed to tear down old main window before recreation: {err}"
                );
                return;
            }
        }

        // Build the fresh main window on the UI thread (with one short retry in
        // case Tauri's internal label cleanup lagged a few milliseconds behind).
        let mut last_err = None;
        for attempt in 0..2 {
            match build_and_surface_main_window_on_ui(&app_handle).await {
                Ok(()) => {
                    last_err = None;
                    gate.recreation_ready = true;
                    break;
                }
                Err(err) => {
                    let retryable = attempt == 0 && err.contains("already exists");
                    last_err = Some(err);
                    if retryable {
                        tokio::time::sleep(std::time::Duration::from_millis(120)).await;
                    } else {
                        break;
                    }
                }
            }
        }

        if let Some(err) = last_err {
            gate.build_timed_out = err == BUILD_TIMEOUT;
            emit_error!(
                System,
                SYS_WINDOW_RECREATE_FAILED,
                "Failed to recreate main window: {err}"
            );
            // `WindowEvent::Destroyed` delegated DNS restoration while reconstruction
            // owned teardown. If no replacement window exists after terminal failure
            // or a build timeout, restore saved DNS in the background (it yields if a
            // window reappears, including one a timed-out build registers late).
            if app_handle.get_webview_window("main").is_none() {
                crate::prism::spawn_runtime_dns_restore(&app_handle);
            }
        }
    });
}

/// Returns `true` when it is safe to proceed with `window.destroy()`, or `false`
/// if a verified zombie browser remained `StillAlive` even after a bounded retry.
#[cfg(target_os = "windows")]
async fn terminate_zombie_browser_before_destroy(
    app: &tauri::AppHandle,
    known_zombie: Option<webview_recovery::ZombieBrowserTarget>,
) -> bool {
    let target = if known_zombie.is_some() {
        known_zombie
    } else if app.get_webview_window("main").is_some() {
        tokio::task::spawn_blocking(|| {
            webview_recovery::probe_browser_health(webview_recovery::PRE_DESTROY_PROBE_TIMEOUT_MS)
                .1
                .zombie_target_to_terminate()
        })
        .await
        .ok()
        .flatten()
    } else {
        None
    };

    if let Some(zombie) = target {
        for attempt in 0..2 {
            let outcome = tokio::task::spawn_blocking(move || {
                webview_recovery::terminate_zombie_browser_if_needed(zombie)
            })
            .await
            .unwrap_or(webview_recovery::ZombieTerminationResult::Inconclusive);
            if outcome != webview_recovery::ZombieTerminationResult::StillAlive {
                return true;
            }
            if attempt == 0 {
                tokio::time::sleep(std::time::Duration::from_millis(800)).await;
            }
        }
        return false;
    }
    true
}

/// Bounded delayed retry (at most 2 automatic retries per generation) when a
/// verified zombie browser remained `StillAlive` after pre-destroy termination
/// attempts. Ensures recovery does not stall waiting for a `WindowEvent::Destroyed`
/// that was never submitted, while preventing unbounded retry loops.
#[cfg(target_os = "windows")]
fn spawn_deferred_zombie_teardown_retry(app: &tauri::AppHandle, failed_generation: Option<u64>) {
    // `(tracked_gen, attempts_for_gen, in_flight_gen)` — scoping the in-flight
    // marker to the generation ensures a newer generation B failing within 2 s
    // is never dropped just because an obsolete retry for generation A is asleep.
    static RETRY_STATE: Mutex<(u64, u8, Option<u64>)> = Mutex::new((0, 0, None));
    const MAX_AUTO_RETRIES_PER_GEN: u8 = 2;

    let gen_key = failed_generation.unwrap_or(0);
    {
        let mut state = RETRY_STATE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.0 != gen_key {
            state.0 = gen_key;
            state.1 = 0;
        }
        if state.1 >= MAX_AUTO_RETRIES_PER_GEN || state.2 == Some(gen_key) {
            return;
        }
        state.1 += 1;
        state.2 = Some(gen_key);
    }

    let app_handle = app.clone();
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        {
            let mut state = RETRY_STATE
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if state.2 == Some(gen_key) {
                state.2 = None;
            }
        }

        let same_gen =
            failed_generation.is_none_or(|gen| webview_recovery::current_generation() == Some(gen));
        if !same_gen
            || is_reconstructing(&app_handle)
            || app_handle.get_webview_window("main").is_none()
            || (failed_generation.is_none() && is_webview_alive_nonblocking(&app_handle))
        {
            return;
        }
        let show_after = app_handle
            .try_state::<WebviewHealth>()
            .is_some_and(|h| matches!(h.lock_lifecycle().late_destroy_recreate, Some(true)));
        schedule_main_window_recreation_for_failed_generation(
            &app_handle,
            show_after,
            failed_generation,
        );
    });
}

/// Bounded 2.5 s watchdog for lightweight-mode `window.destroy()` teardown.
///
/// If `WindowEvent::Destroyed` is delayed or missed (e.g. a hung `WebView2`
/// child stalls native teardown), clears `lightweight_destroying` at the
/// deadline so future tray/shortcut Show clicks are never swallowed permanently,
/// and fulfills any Show click that was already coalesced while waiting.
fn spawn_lightweight_destroy_watchdog(app: &tauri::AppHandle, seq: u64) {
    let app_handle = app.clone();
    tauri::async_runtime::spawn(async move {
        let notify = app_handle
            .try_state::<WebviewHealth>()
            .map(|health| std::sync::Arc::clone(&health.destroy_notify));
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(2_500);

        loop {
            let still_active = app_handle.try_state::<WebviewHealth>().is_some_and(|h| {
                let lifecycle = h.lock_lifecycle();
                lifecycle.lightweight_destroying && lifecycle.lightweight_destroy_seq == seq
            });
            if !still_active {
                return;
            }
            let now = tokio::time::Instant::now();
            if now >= deadline || app_handle.get_webview_window("main").is_none() {
                break;
            }
            let step = (deadline - now).min(std::time::Duration::from_millis(50));
            if let Some(n) = notify.as_ref() {
                let _ = tokio::time::timeout(step, n.notified()).await;
            } else {
                tokio::time::sleep(step).await;
            }
        }

        let main_absent = app_handle.get_webview_window("main").is_none();
        let had_show = app_handle.try_state::<WebviewHealth>().is_some_and(|h| {
            h.lock_lifecycle()
                .timeout_lightweight_destroy(seq, main_absent)
        });
        if had_show && main_absent {
            show_or_recreate_main_window(&app_handle);
        }
    });
}

/// Request destruction of `"main"` without blocking the Tokio runtime and wait
/// (bounded to 2.5 s total covering BOTH the `destroy()` dispatch and registry
/// removal) until `"main"` is actually removed from Tauri's window registry.
async fn destroy_main_window_and_wait(app: &tauri::AppHandle) -> Result<(), String> {
    let Some(window) = app.get_webview_window("main") else {
        return Ok(());
    };

    let notify = app
        .try_state::<WebviewHealth>()
        .map(|health| std::sync::Arc::clone(&health.destroy_notify));

    // Register notification listener BEFORE triggering `window.destroy()` so
    // fast teardown cannot cause a missed wakeup.
    let notified = notify.as_ref().map(|n| n.notified());
    tokio::pin!(notified);
    if let Some(fut) = notified.as_mut().as_pin_mut() {
        fut.enable();
    }

    let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(2_500);
    // Run `window.destroy()` off the async worker thread and bound it with the
    // shared teardown deadline so a stuck native `DestroyWindow` cannot stall
    // the reconstruction task forever.
    let mut destroy_task = tokio::task::spawn_blocking(move || window.destroy());
    let mut destroy_done = false;
    let mut destroy_error: Option<String> = None;

    while app.get_webview_window("main").is_some() || !destroy_done {
        let now = tokio::time::Instant::now();
        if now >= deadline {
            break;
        }
        let step = (deadline - now).min(std::time::Duration::from_millis(25));
        tokio::select! {
            res = &mut destroy_task, if !destroy_done => {
                destroy_done = true;
                match res {
                    Ok(Ok(())) => {}
                    Ok(Err(err)) => destroy_error = Some(err.to_string()),
                    Err(join_err) => destroy_error = Some(format!("destroy task failed: {join_err}")),
                }
                if app.get_webview_window("main").is_none() {
                    break;
                }
            }
            () = async {
                if let Some(fut) = notified.as_mut().as_pin_mut() {
                    fut.await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {
                if let Some(n) = notify.as_ref() {
                    notified.set(Some(n.notified()));
                    if let Some(rearmed) = notified.as_mut().as_pin_mut() {
                        rearmed.enable();
                    }
                }
                if app.get_webview_window("main").is_none() && destroy_done {
                    break;
                }
            }
            () = tokio::time::sleep(step) => {}
        }
    }

    if app.get_webview_window("main").is_some() {
        if let Some(err) = destroy_error {
            return Err(format!(
                "window.destroy() failed ({err}) and 'main' is still registered"
            ));
        }
        return Err("timed out waiting 2.5s for old 'main' window removal".to_owned());
    }
    Ok(())
}

const BUILD_TIMEOUT: &str = "Main window build timed out";

/// Dispatch `recreate_main_window` onto the main UI thread and await its result.
async fn build_and_surface_main_window_on_ui(app: &tauri::AppHandle) -> Result<(), String> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    let app_ui = app.clone();
    app.run_on_main_thread(move || {
        // The UI queue can drain after the caller has already timed out.
        if tx.is_closed() {
            let retry = app_ui.try_state::<WebviewHealth>().is_some_and(|h| {
                let lifecycle = h.lock_lifecycle();
                lifecycle.pending_show_after_recreate && !lifecycle.reconstructing
            });
            if retry {
                show_or_recreate_main_window(&app_ui);
            }
            return;
        }
        // A build that outlived an earlier timeout may already have registered
        // `main`: adopt it instead of failing on the existing label.
        let built = app_ui
            .get_webview_window("main")
            .map_or_else(|| recreate_main_window(&app_ui), Ok);
        let res = match built {
            Ok(window) => {
                let should_show = app_ui
                    .try_state::<WebviewHealth>()
                    .is_some_and(|h| h.lock_lifecycle().take_pending_show());
                if should_show {
                    surface_main_window(&app_ui, &window);
                }
                Ok(())
            }
            Err(e) => Err(e.to_string()),
        };
        let _ = tx.send(res);
    })
    .map_err(|e| e.to_string())?;

    wait_for_ui_build(rx, std::time::Duration::from_secs(15)).await
}

async fn wait_for_ui_build(
    rx: tokio::sync::oneshot::Receiver<Result<(), String>>,
    limit: std::time::Duration,
) -> Result<(), String> {
    tokio::time::timeout(limit, rx)
        .await
        .map_err(|_elapsed| BUILD_TIMEOUT.to_owned())?
        .map_err(|err| format!("Main thread dropped window recreation channel: {err}"))?
}

/// Full third-party license texts shipped with the app. The file is embedded
/// at compile time from the copy that is also bundled as a package resource,
/// so the in-app viewer and the installed file can never diverge. It is
/// generated from the workspace lockfiles by scripts/generate-licenses.sh.
#[tauri::command]
const fn get_third_party_licenses() -> &'static str {
    include_str!("../THIRD-PARTY-LICENSES.txt")
}

// Only the renderer that owns this handoff may release it. A stale
// completion from a destroyed window cannot cancel a replacement claim.
static TRAY_OWNER: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

#[tauri::command]
fn claim_tray_tun(owner: String) -> bool {
    // Windows uses the native admission ticket instead of the legacy flag.
    if cfg!(windows) {
        return true;
    }
    let mut current = TRAY_OWNER
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if current.is_some() || !core_manager::try_acquire_tun_toggle() {
        return false;
    }
    *current = Some(owner);
    true
}

// The flag and its owner must change together under the same lock.
#[allow(clippy::significant_drop_tightening)]
fn clear_tray_owner(owner: Option<&str>) {
    let mut current = TRAY_OWNER
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if current.is_some() && (owner.is_none() || current.as_deref() == owner) {
        *current = None;
        core_manager::release_tun_toggle();
    }
}

#[tauri::command]
#[allow(clippy::needless_pass_by_value)]
fn release_tun_toggle(owner: String) {
    clear_tray_owner(Some(&owner));
}

#[tauri::command]
async fn get_settings(app: tauri::AppHandle) -> Result<Settings, String> {
    tokio::task::spawn_blocking(move || {
        app.state::<SettingsState>()
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    })
    .await
    .map_err(|error| error.to_string())
}

#[tauri::command]
#[allow(clippy::needless_pass_by_value)]
#[allow(clippy::significant_drop_tightening)]
async fn save_settings(app: tauri::AppHandle, settings: Settings) -> Result<(), String> {
    tokio::task::spawn_blocking(move || save_settings_blocking(&app, settings))
        .await
        .map_err(|error| error.to_string())?
}

fn save_settings_blocking(app: &tauri::AppHandle, settings: Settings) -> Result<(), String> {
    // The incoming snapshot's `mode` is never read here (it is replaced by the
    // authoritative value below), so validating it could only reject a save
    // without protecting anything: a hand-edited or legacy `settings.json`
    // spelling (`"Global"`) is handed back by `get_settings`, carried into the
    // next full snapshot, and would then fail *every* later save even though the
    // persisted mode is kept unchanged. Mode validation lives in `patch_settings`
    // and `switch_mode`, the only paths that can actually write the field.
    // Poison is recoverable: like `commit_settings`, this writer publishes its
    // snapshot only after `persist_settings` succeeds, so a panicked holder
    // cannot have left a half-edited value behind.
    let state = app.state::<SettingsState>();
    let mut guard = state
        .0
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    // Preserve the authoritative mode unconditionally: `switch_mode` owns live
    // mode changes (it applies the change to the live core first), so a
    // full-snapshot save must never overwrite it — not even with `mode: null`,
    // which a snapshot simply carries when no mode has been persisted yet
    // (fresh install) or when it was read before a concurrent switch. Honoring
    // that null would silently revert the user's choice on the next start.
    // Clearing the preference is an explicit reset and goes through
    // `patch_settings` with an explicit `mode: null`.
    let mut next = settings;
    next.mode.clone_from(&guard.mode);
    // `tun_enabled` is owned the same way `mode` is: the TUN commands apply the
    // change to the running core first, so a full-snapshot save must not carry a
    // stale value back over it. macOS startup reads this to choose the TUN path,
    // so losing it can start the core on the wrong path.
    next.tun_enabled = guard.tun_enabled;
    // `encrypt_configs` is owned by `patch_settings`, which runs the profile
    // encrypt/decrypt transform with it. Taking it from a full snapshot would
    // flip the flag with no transform, leaving the flag and the profile files
    // disagreeing.
    next.encrypt_configs = guard.encrypt_configs;
    // Diagnostic preferences are changed/reset through patch_settings. A DNS
    // or card-order snapshot must not restore older values over those writes.
    next.latency_test_url.clone_from(&guard.latency_test_url);
    next.speed_test_url.clone_from(&guard.speed_test_url);
    next.speed_test_max_secs = guard.speed_test_max_secs;
    next.speed_test_enabled = guard.speed_test_enabled;
    next.show_exit_ip = guard.show_exit_ip;
    // The system proxy bypass list is saved by its own dialog as a patch.
    next.sys_proxy_bypass.clone_from(&guard.sys_proxy_bypass);
    next.sys_proxy_bypass_local = guard.sys_proxy_bypass_local;
    // The official notices switch saves itself as a patch.
    next.notices_enabled = guard.notices_enabled;
    // DNS choices and server edits also use patch_settings. An unrelated
    // full snapshot must not restore the values from before those edits.
    next.dns_rewrite_enabled = guard.dns_rewrite_enabled;
    next.dns_nameservers.clone_from(&guard.dns_nameservers);
    next.dns_fallbacks.clone_from(&guard.dns_fallbacks);
    next.webrtc_leak_protection = guard.webrtc_leak_protection;
    keep_backend_owned(&mut next, &guard);
    let global_prefs_changed = guard.to_global_prefs() != next.to_global_prefs();
    let snapshot = next.clone();
    // Persist before publishing the snapshot in memory, so a failed write cannot
    // leave memory holding settings that `settings.json` does not (and vice
    // versa). The lock is still held, so the ordering is also safe against
    // `switch_mode`'s persistence: no stale snapshot can land before this one.
    persist_settings(app, &snapshot)?;
    *guard = next;
    drop(guard);
    if global_prefs_changed {
        crate::prism::host::clear_combined_rebuild_confirmed();
    }
    Ok(())
}

/// Keep the values that only dedicated commands write.
///
/// `update_proxy_selection`, `update_primary_group_preference`,
/// `update_last_config`, `update_subscription_user_agent` and a profile rename
/// or delete change these under the settings lock; the frontend never writes
/// them through a full save. A full snapshot read before such a write would
/// otherwise put the older value back and lose the user's latest proxy choice,
/// the profile they just switched to, or the subscription User-Agent.
fn keep_backend_owned(next: &mut Settings, current: &Settings) {
    // A stale full UI snapshot cannot undo a confirmed kernel preference.
    next.kernel = current.kernel;
    next.node_federation = current.node_federation;
    next.protect_during_disconnect = current.protect_during_disconnect;
    next.last_config.clone_from(&current.last_config);
    next.last_proxy_selection
        .clone_from(&current.last_proxy_selection);
    next.primary_group_preference
        .clone_from(&current.primary_group_preference);
    next.subscription_user_agent
        .clone_from(&current.subscription_user_agent);
}

/// Set once setup has created the config's `"main"` window; see the
/// `RunEvent::Opened` handler.
#[cfg(target_os = "macos")]
static APP_READY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Serializes the `encrypt_configs` profile transform *and* every profile write.
///
/// Held across the whole encrypt/decrypt batch, and *not* the settings lock —
/// the transform does file I/O and can take a while, while the settings lock
/// guards the in-memory snapshot. The transform must not run without some such
/// guard: it is the only step whose effect is not captured by the persisted
/// value, so two concurrent patches could otherwise apply the transforms in the
/// opposite order to their persisted values and leave the profiles encrypted
/// under `encrypt_configs: false`.
///
/// Profile *writes* take it too, and that is not redundant: without it a save
/// can land between the batch's read of a file and its write of it, and the
/// batch then overwrites the just-saved content with what it read.
///
/// Always acquire this *before* the settings lock, never after. Both callers
/// follow that order — the transform reads the authoritative value under the
/// settings lock while holding this guard — so acquiring it the other way round
/// would deadlock the two against each other.
pub(crate) static PROFILE_CRYPTO_TRANSFORM: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Acquire [`PROFILE_CRYPTO_TRANSFORM`], recovering it if poisoned.
///
/// The mutex guards no data: it only serializes profile writers against the
/// encryption batch. A holder that panicked can leave profiles in mixed forms,
/// but every reader detects the form per file and every writer re-reads the
/// authoritative setting, so nothing the next holder relies on is broken.
/// Refusing instead would fail every later profile save for the rest of the
/// process.
pub(crate) fn lock_profile_transform() -> std::sync::MutexGuard<'static, ()> {
    PROFILE_CRYPTO_TRANSFORM
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Acquire [`PROFILE_CRYPTO_TRANSFORM`] like [`lock_profile_transform`], but
/// give up after `wait`: for a caller that holds the core start lock
/// meanwhile, which an encryption batch holding the transform for long must
/// not keep from every start. `None` when it was still held then.
pub(crate) fn lock_profile_transform_within(
    wait: std::time::Duration,
) -> Option<std::sync::MutexGuard<'static, ()>> {
    let deadline = std::time::Instant::now() + wait;
    loop {
        match PROFILE_CRYPTO_TRANSFORM.try_lock() {
            Ok(guard) => return Some(guard),
            Err(std::sync::TryLockError::Poisoned(poisoned)) => return Some(poisoned.into_inner()),
            Err(std::sync::TryLockError::WouldBlock) => {}
        }
        let now = std::time::Instant::now();
        if now >= deadline {
            return None;
        }
        std::thread::sleep((deadline - now).min(std::time::Duration::from_millis(25)));
    }
}

/// Atomically patch a subset of settings fields.
/// Accepts a JSON object of partial updates and merges them into the
/// existing settings under the Mutex lock, then persists.
/// This avoids the Read-Modify-Write race condition of GET + SAVE.
/// Only valid field types are applied; malformed values are ignored and
/// Deserialization failures are logged to stderr.
///
/// Async with the body on the blocking pool: an encryption toggle waits for and
/// then holds the profile-transform lock while it rewrites every profile, and a
/// sync command would do that on the main thread and freeze the window.
#[tauri::command]
async fn patch_settings(app: tauri::AppHandle, patch: serde_json::Value) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || patch_settings_blocking(&app, &patch))
        .await
        .map_err(|e| format!("Settings patch task failed: {e}"))?
}

#[tauri::command]
#[allow(clippy::needless_pass_by_value)] // Tauri deserializes the argument list by value.
fn find_reserved_core_arg(args: Vec<String>) -> Option<String> {
    match zephyr_kernel::mihomo::DESCRIPTOR.filter_custom_args(&args) {
        Err(zephyr_kernel::LaunchError::BlockedArgument(flag)) => Some(flag),
        _ => None,
    }
}

#[allow(clippy::cognitive_complexity)]
fn patch_settings_blocking(
    app: &tauri::AppHandle,
    patch: &serde_json::Value,
) -> Result<(), String> {
    if let Some(value) = patch.get("custom_args") {
        if let Ok(args) = serde_json::from_value(value.clone()) {
            if let Some(flag) = find_reserved_core_arg(args) {
                return Err(format!("reserved_core_arg: {flag}"));
            }
        }
    }
    // A failed Linux startup can restore an unset preference only while
    // stopped. A live reset must go through the checked controller read.
    #[cfg(target_os = "linux")]
    let tun_start_guard = if patch.get("tun_enabled").is_some() {
        Some(
            core_manager::core::CORE_START_LOCK
                .try_lock()
                .map_err(|_busy| "TUN reset during core replacement")?,
        )
    } else {
        None
    };
    // Serialize DNS intent with overlays and TUN resets with device handoffs.
    // Take the runtime writer lock before acquiring settings.
    let runtime_config_guard = if [
        "dns_rewrite_enabled",
        "dns_nameservers",
        "dns_fallbacks",
        "webrtc_leak_protection",
        "tun_enabled",
    ]
    .iter()
    .any(|field| patch.get(*field).is_some())
    {
        Some(config_manager::lock_run_config_within(
            std::time::Duration::from_secs(5),
        )?)
    } else {
        None
    };
    #[cfg(any(windows, target_os = "macos"))]
    if patch.get("tun_enabled").is_some() {
        return Err("TUN reset requires a checked device state".to_owned());
    }
    #[cfg(target_os = "linux")]
    if tun_start_guard.is_some()
        && !app
            .state::<CoreState>()
            .0
            .lock()
            .is_ok_and(|core| core_manager::core::tun_manager::stopped_for_tun_reset(&core))
    {
        return Err("TUN reset requires a stopped core".to_owned());
    }
    let state = app.state::<SettingsState>();
    // Poison is recoverable for the same reason as in `save_settings`.
    let mut lock_guard = state
        .0
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    // Work on a copy and publish it only once the write succeeds. Publishing
    // first meant a failed `persist_settings` left memory holding settings that
    // `settings.json` did not, so the next read and the next save disagreed.
    let mut guard = lock_guard.clone();
    let mut modified = false;
    if let serde_json::Value::Object(map) = patch {
        for field in ["dns_nameservers", "dns_fallbacks"] {
            if let Some(value) = map.get(field) {
                let _: Option<Vec<String>> =
                    serde_json::from_value(value.clone()).map_err(|_error| {
                        format!("Invalid {field}: expected an array of strings or null")
                    })?;
            }
        }
        for field in ["latency_test_url", "speed_test_url"] {
            if let Some(value) = map.get(field) {
                if !value.is_string() && !value.is_null() {
                    return Err(format!("Invalid {field}: expected a string or null"));
                }
                if let Some(address) = value.as_str().filter(|address| !address.trim().is_empty()) {
                    crate::speed_test::checked_url(address)
                        .map_err(|error| format!("Invalid {field}: {error}"))?;
                }
            }
        }
        if let Some(value) = map.get("speed_test_max_secs") {
            let duration: Option<u32> =
                serde_json::from_value(value.clone()).map_err(|_error| {
                    "Invalid speed_test_max_secs: expected a nonnegative integer or null".to_owned()
                })?;
            if duration.is_some_and(|seconds| {
                !(1..=crate::speed_test::MAX_SECS).contains(&u64::from(seconds))
            }) {
                return Err(format!(
                    "Invalid speed_test_max_secs: expected 1 to {} seconds or null",
                    crate::speed_test::MAX_SECS
                ));
            }
        }
        for field in [
            "show_exit_ip",
            "speed_test_enabled",
            "sys_proxy_bypass_local",
            "notices_enabled",
        ] {
            if let Some(value) = map.get(field) {
                if !value.is_boolean() && !value.is_null() {
                    return Err(format!("Invalid {field}: expected a boolean or null"));
                }
            }
        }
        if let Some(value) = map.get("sys_proxy_bypass") {
            if !value.is_null() {
                let entries = value.as_array().ok_or_else(|| {
                    "Invalid sys_proxy_bypass: expected an array or null".to_owned()
                })?;
                if entries.len() > 500 {
                    return Err(
                        "Invalid sys_proxy_bypass: exceeds maximum of 500 entries".to_owned()
                    );
                }
                for item in entries {
                    let s = item.as_str().ok_or_else(|| {
                        "Invalid sys_proxy_bypass: every entry must be a string".to_owned()
                    })?;
                    if !sys_proxy::is_valid_bypass_entry(s.trim()) {
                        return Err(format!("Invalid sys_proxy_bypass entry: {s}"));
                    }
                }
            }
        }
        // Validate encrypt_configs before mutating state to prevent inconsistent in-memory state
        if let Some(v) = map.get("encrypt_configs") {
            if matches!(serde_json::from_value::<bool>(v.clone()), Ok(true))
                && !is_machine_key_persisted()
            {
                return Err("Cannot enable config encryption: machine key is not persisted. Encrypted data would be lost on restart.".to_owned());
            }
        }
        // A non-null mode is refused here rather than silently dropped the
        // way `save_settings` drops it: applying a settings-only value would
        // desynchronize the persisted preference from the live core.
        if let Some(v) = map.get("mode") {
            if !v.is_null() {
                match serde_json::from_value::<String>(v.clone()) {
                    Ok(val) => {
                        if !matches!(val.as_str(), "rule" | "global" | "direct") {
                            return Err(format!("Invalid mode: {val}"));
                        }
                    }
                    Err(_) => {
                        return Err("Invalid mode: expected string or null".to_owned());
                    }
                }
                // Reject here rather than after the field patches below: the
                // whole patch is refused, so applying any other field first
                // would leave memory out of sync with `settings.json`.
                return Err(
                    "Mode changes must go through switch_mode; use null to reset the preference"
                        .to_owned(),
                );
            }
        }
        macro_rules! patch_field {
            ($field:ident) => {
                if let Some(v) = map.get(stringify!($field)) {
                    if let Ok(val) = serde_json::from_value(v.clone()) {
                        guard.$field = val;
                        modified = true;
                    } else {
                        emit_warn!(
                            Core,
                            CORE_START_FAILED,
                            "failed to deserialize field '{}' as {}",
                            stringify!($field),
                            std::any::type_name_of_val(&guard.$field)
                        );
                    }
                }
            };
        }
        patch_field!(theme);
        // The settings page saves its own switches and arguments as a patch,
        // so a full snapshot read before another write cannot undo that write.
        patch_field!(close_to_tray);
        patch_field!(lightweight_mode);
        patch_field!(silent_start);
        patch_field!(auto_update);
        patch_field!(auto_update_client);
        patch_field!(autostart);
        patch_field!(hide_timeout_nodes);
        patch_field!(latency_test_url);
        patch_field!(speed_test_url);
        patch_field!(speed_test_max_secs);
        if let Some(value) = map.get("show_exit_ip") {
            guard.show_exit_ip = value.as_bool().unwrap_or(false);
            modified = true;
        }
        if let Some(value) = map.get("speed_test_enabled") {
            guard.speed_test_enabled = value.as_bool().unwrap_or(false);
            modified = true;
        }
        patch_field!(custom_args);
        patch_field!(kernel_mirror);
        if let Some(value) = map.get("sys_proxy_bypass") {
            if value.is_null() {
                guard.sys_proxy_bypass.clear();
                modified = true;
            } else if let Ok(val) = serde_json::from_value::<Vec<String>>(value.clone()) {
                guard.sys_proxy_bypass = val;
                modified = true;
            }
        }
        patch_field!(sys_proxy_bypass_local);
        patch_field!(notices_enabled);
        // A non-null mode was already rejected during validation, so only an
        // explicit null (Restore Defaults) reaches here: it is an intentional
        // preference reset, not a live mode change. Live mode changes go
        // through `switch_mode`, which applies the change to the core and
        // bumps `USER_MODE_GENERATION` under the restore lock; a
        // settings-only value would desynchronize the persisted preference
        // from the live core.
        if let Some(v) = map.get("mode") {
            debug_assert!(v.is_null());
            guard.mode = None;
            modified = true;
        }
        // `tun_enabled` is owned the same way `mode` is: the TUN commands apply the
        // change to the running core (and to `run_config.yaml`) before recording
        // it, so a settings-only value could persist a flag that disagrees with
        // what the core is actually doing. macOS startup reads this flag to
        // choose the TUN path.
        //
        // A non-null value is refused before any field is applied, so that a
        // rejected patch cannot leave half of it in memory. `null` is the
        // stopped-startup rollback on Linux. Live resets use reset_hosted_tun.
        if let Some(v) = map.get("tun_enabled") {
            if !v.is_null() {
                return Err(
                    "TUN changes must go through the TUN commands; use null to reset the preference"
                        .to_owned(),
                );
            }
            guard.tun_enabled = None;
            modified = true;
        }
        patch_field!(mixed_port);
        patch_field!(socks_port);
        patch_field!(http_port);
        patch_field!(ipv6);
        patch_field!(allow_lan);
        patch_field!(unified_delay);
        patch_field!(dns_rewrite_enabled);
        patch_field!(dns_nameservers);
        patch_field!(dns_fallbacks);
        patch_field!(webrtc_leak_protection);
        if let Some(value) = map.get("ui_scale") {
            let scale = value
                .as_f64()
                .filter(|scale| (0.5..=2.0).contains(scale))
                .ok_or_else(|| "Scale must be between 0.5 and 2.0".to_owned())?;
            guard.ui_scale = scale;
            modified = true;
        }
        patch_field!(theme_mode);
        patch_field!(app_opacity);
        patch_field!(node_scroll);
        patch_field!(failover_enabled);
        patch_field!(network_optim_auto_apply);
        patch_field!(encrypt_configs);
        patch_field!(log_app_enabled);
        patch_field!(log_core_enabled);
        patch_field!(log_retention_days);
        patch_field!(log_max_file_mb);
        patch_field!(copy_env_format);
        // Validate home_page_mode: only accept 'minimal', 'console', or null (reset to default)
        if let Some(v) = map.get("home_page_mode") {
            if v.is_null() {
                guard.home_page_mode = None;
                modified = true;
            } else if let Ok(val) = serde_json::from_value::<String>(v.clone()) {
                if val == "minimal" || val == "console" {
                    guard.home_page_mode = Some(val);
                    modified = true;
                } else {
                    emit_warn!(
                        Core,
                        CORE_START_FAILED,
                        "rejected invalid home_page_mode: {:?}",
                        val
                    );
                }
            } else {
                emit_warn!(
                    Core,
                    CORE_START_FAILED,
                    "rejected non-string home_page_mode: {:?}",
                    v
                );
            }
        }
    }
    if !modified {
        return Ok(());
    }

    let snapshot = guard;

    // Handle encrypt_configs toggle: the profile directory is resolved *before*
    // the write below, not after. Path resolution can fail, and reaching it
    // once `encrypt_configs` is already persisted would leave the setting
    // describing the opposite state with the profiles still in the previous one
    // — the exact disagreement that persisting before transforming exists to
    // avoid. Resolving early leaves the transform itself as the only remaining
    // step, and it cannot fail on the path.
    let resolved_profiles_dir = if patch.get("encrypt_configs").is_some() {
        Some(
            core_manager::resolve_app_paths(app)
                .map_err(|e| format!("Failed to resolve app paths: {e}"))?
                .profiles_dir,
        )
    } else {
        None
    };

    // Same reasoning for the app log directory. Returning after `settings.json`
    // has already been written would report a failed save for values that *were*
    // saved, and would skip the `log_core_enabled` / `log_max_file_mb` effects
    // below — leaving the app logging under the old limits while the settings
    // say otherwise. Resolving here makes the only remaining failure mode the
    // one that has not happened yet.
    let resolved_log_root = if patch.get("log_app_enabled").is_some() && snapshot.log_app_enabled {
        Some(
            core_manager::resolve_app_paths(app)
                .map_err(|e| format!("Failed to resolve app paths: {e}"))?
                .app_data_dir,
        )
    } else {
        None
    };

    // Persist while still holding the settings lock, so the disk write and
    // the in-memory publication are atomic with respect to `switch_mode`'s
    // persistence: a stale snapshot can never land after a newer mode.
    // Publishing only after a successful write keeps memory and
    // `settings.json` from diverging when the write fails.
    let global_prefs_changed = lock_guard.to_global_prefs() != snapshot.to_global_prefs();
    persist_settings(app, &snapshot)?;
    *lock_guard = snapshot.clone();
    drop(lock_guard);
    // Retire the old override before a replacement can publish a new one.
    if patch
        .get("tun_enabled")
        .is_some_and(serde_json::Value::is_null)
    {
        core_manager::core::tun_manager::clear_live_tun_override();
    }
    drop(runtime_config_guard);
    #[cfg(target_os = "linux")]
    drop(tun_start_guard);
    if global_prefs_changed {
        crate::prism::host::clear_combined_rebuild_confirmed();
    }

    // Side effects run only after the new value is durably stored, and outside
    // the settings lock (the profile transforms touch files and can take a
    // while).
    //
    // Order matters most for `encrypt_configs`: encrypting the profiles before
    // the write would, on a failed write, leave encrypted files on disk while
    // `encrypt_configs` still reads false — so the next start would not decrypt
    // them. Everything below reads from the persisted snapshot rather than the
    // working copy for the same reason.

    // Handle encrypt_configs toggle: batch encrypt/decrypt profile files.
    //
    // A labelled block rather than early returns: the value is already
    // persisted by this point, so bailing out of the whole command would skip
    // every later side effect. A patch carrying `encrypt_configs` together with
    // `log_app_enabled` / `log_core_enabled` / `log_max_file_mb` would persist
    // the log settings without ever applying them to the running writer, and
    // report success — the app keeps logging under the old limits until restart.
    // Each skip below therefore abandons only the transform.
    if patch.get("encrypt_configs").is_some() {
        'transform: {
            // Serialized separately from the settings lock. Running the transform
            // outside that lock (above) is what allows two concurrent patches to
            // apply the transforms in the opposite order to their persisted values:
            // an enable patch could persist `true`, pause, and have a disable patch
            // persist `false` and decrypt first — leaving the setting `false` with
            // the profiles still encrypted, which the next start would then refuse
            // to decrypt.
            let transform_guard = lock_profile_transform();
            // Re-read the authoritative value under the transform lock: a later
            // patch may already have applied the opposite toggle while this one was
            // waiting, and running the stale transform would put the files back out
            // of step with the flag.
            let authoritative =
                crate::core_manager::core::crypto::authoritative_encrypt_configs(app);
            let Some(profiles_dir) = resolved_profiles_dir else {
                // Unreachable: guarded by the same condition that resolved the path
                // above. Handled rather than unwrapped so a future divergence
                // cannot skip the transform and leave the files disagreeing with the
                // persisted flag.
                drop(transform_guard);
                emit_warn!(
                    Config,
                    CONFIG_ENCRYPT_FAILED,
                    "Profile encryption transform skipped: the profile directory was not resolved"
                );
                break 'transform;
            };
            let result = if authoritative {
                encrypt_all_profiles(&profiles_dir)
            } else {
                // No file is sanitized here (`None`), so the refused
                // list is always empty; only the error matters.
                decrypt_all_profiles(&profiles_dir, None).0
            };
            drop(transform_guard);
            match result {
                Err(e) if authoritative => {
                    emit_warn!(
                        Config,
                        CONFIG_ENCRYPT_FAILED,
                        "Failed to encrypt some profiles: {e}"
                    );
                }
                Err(e) => {
                    emit_warn!(
                        Config,
                        CONFIG_DECRYPT_FAILED,
                        "Failed to decrypt some profiles: {e}"
                    );
                }
                Ok(()) => {}
            }
        }
    }

    // Handle log_app_enabled toggle: initialize writer or deactivate persistence.
    // Labelled for the same reason as the transform block above: every path here
    // has to reach the log_core_enabled and log_max_file_mb blocks below.
    if patch.get("log_app_enabled").is_some() {
        'app_log: {
            if snapshot.log_app_enabled {
                // Resolved before the persist above; the guard that produced it
                // is the same condition, so this cannot be `None` here. Handled
                // rather than unwrapped so a future divergence skips only the
                // writer instead of aborting the remaining side effects.
                let Some(log_root) = resolved_log_root else {
                    emit_warn!(
                        Core,
                        CORE_START_FAILED,
                        "App log writer not initialized: the log directory was not resolved"
                    );
                    break 'app_log;
                };
                if !backend_event::is_app_log_active() {
                    backend_event::init_app_log_writer(log_root, snapshot.log_max_file_mb);
                } else {
                    backend_event::set_app_log_active(true);
                }
            } else {
                backend_event::set_app_log_active(false);
            }
        }
    }

    // Handle log_core_enabled toggle
    if patch.get("log_core_enabled").is_some() {
        core_manager::core::LOG_CORE_ENABLED.store(
            snapshot.log_core_enabled,
            std::sync::atomic::Ordering::Relaxed,
        );
    }

    // Update max file size if changed
    if patch.get("log_max_file_mb").is_some() {
        core_manager::core::LOG_MAX_FILE_MB.store(
            snapshot.log_max_file_mb,
            std::sync::atomic::Ordering::Relaxed,
        );
        backend_event::set_app_log_max_file_mb(snapshot.log_max_file_mb);
    }

    Ok(())
}

/// Atomically update a single proxy selection entry in settings.
/// Avoids the Read-Modify-Write race condition of fetching all settings,
/// mutating, and saving back.
/// v2: stores { group, node } as JSON; `group_name` is optional for backward compat.
#[tauri::command]
#[allow(clippy::needless_pass_by_value)]
fn update_proxy_selection(
    app: tauri::AppHandle,
    profile_name: String,
    node_name: String,
    group_name: Option<String>,
) -> Result<(), String> {
    // Validate inputs to prevent settings bloat from webview
    let safe_name = zephyr_core::config::sanitizer::sanitize_config_file_name(profile_name)
        .map_err(|e| e.to_string())?;
    if safe_name.len() > 256
        || node_name.len() > 256
        || group_name.as_ref().is_some_and(|g| g.len() > 256)
    {
        return Err("Profile name, node name or group name too long".to_owned());
    }
    let value = serde_json::json!({
        "node": node_name,
        "group": group_name,
    })
    .to_string();
    let paths = core_manager::resolve_app_paths(&app)?;
    commit_settings(&app, |s| {
        // Checked under the settings lock, which the profile delete takes
        // after removing the file to drop its choices.
        if !core_manager::core::profile_file_is_absent(&paths, &safe_name) {
            s.last_proxy_selection.insert(safe_name, value);
        }
    })
}

/// Atomically update the primary group preference for a profile.
#[tauri::command]
#[allow(clippy::needless_pass_by_value)]
fn update_primary_group_preference(
    app: tauri::AppHandle,
    profile_name: String,
    group_name: String,
) -> Result<(), String> {
    let safe_name = zephyr_core::config::sanitizer::sanitize_config_file_name(profile_name)
        .map_err(|e| e.to_string())?;
    if safe_name.len() > 256 || group_name.len() > 256 {
        return Err("Profile name or group name too long".to_owned());
    }
    let paths = core_manager::resolve_app_paths(&app)?;
    commit_settings(&app, |s| {
        // As for the node choice above.
        if !core_manager::core::profile_file_is_absent(&paths, &safe_name) {
            s.primary_group_preference.insert(safe_name, group_name);
        }
    })
}

/// Atomically update the subscription User-Agent in settings.
/// Avoids Read-Modify-Write race condition.
#[tauri::command]
#[allow(clippy::needless_pass_by_value)]
fn update_subscription_user_agent(
    app: tauri::AppHandle,
    user_agent: Option<String>,
) -> Result<(), String> {
    if let Some(ua) = user_agent.as_deref() {
        let trimmed = ua.trim();
        if !trimmed.is_empty() {
            zephyr_core::config::subscription::validate_user_agent(trimmed)
                .map_err(|e| e.to_string())?;
        }
    }
    commit_settings(&app, |s| {
        s.subscription_user_agent = user_agent
            .map(|ua| ua.trim().to_owned())
            .filter(|ua| !ua.is_empty());
    })
}

/// Atomically update the last active config name in settings.
/// Avoids the Read-Modify-Write race condition of `GET_SETTINGS` → modify → `SAVE_SETTINGS`.
#[tauri::command]
#[allow(clippy::needless_pass_by_value)]
fn update_last_config(app: tauri::AppHandle, config_name: String) -> Result<(), String> {
    let safe_name = zephyr_core::config::sanitizer::sanitize_config_file_name(config_name)
        .map_err(|e| e.to_string())?;
    if safe_name.len() > 256 {
        return Err("Config name too long".to_owned());
    }
    commit_settings(&app, |s| {
        s.last_config = Some(safe_name);
    })
}

/// Apply `mutate` to a copy of the settings, persist it, and publish it to
/// memory, all while holding the settings lock.
///
/// Every settings writer must persist under the lock: a snapshot written after
/// the lock is released can land on disk after a newer one (a TUN or mode
/// change, say) and silently revert it for the next launch. Publishing only
/// after a successful write keeps memory and `settings.json` from diverging.
pub(crate) fn commit_settings(
    app: &tauri::AppHandle,
    mutate: impl FnOnce(&mut Settings),
) -> Result<(), String> {
    let state = app.state::<SettingsState>();
    // Poison is recoverable: every writer edits a clone and publishes it only
    // after persisting, so the value behind a poisoned lock is never half-applied.
    let mut guard = state
        .0
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut next = guard.clone();
    mutate(&mut next);
    persist_settings(app, &next)?;
    *guard = next;
    drop(guard);
    Ok(())
}

/// Persist settings to settings.json (without touching in-memory state).
/// Callers must hold the settings lock across this call (see `commit_settings`).
///
/// NOTE: Settings are stored as plaintext JSON. Do NOT add sensitive fields
/// (tokens, passwords, API keys) to the `Settings` struct — use `crypto.rs`
/// obfuscation or the system keychain instead.
pub(crate) fn persist_settings(app: &tauri::AppHandle, settings: &Settings) -> Result<(), String> {
    let paths = core_manager::resolve_app_paths(app)?;
    let path = paths.app_data_dir;
    if !path.exists() {
        fs::create_dir_all(&path).map_err(|e| format!("Failed to create config dir: {e}"))?;
    }
    let file_path = path.join("settings.json");
    let json_str = serde_json::to_string(settings)
        .map_err(|e| format!("Failed to serialize settings: {e}"))?;
    // A truncated settings.json would block the next start.
    core_manager::core::secure_io::write_file_secure_atomic(&file_path, &json_str)
        .map_err(|e| format!("Failed to write settings.json: {e}"))?;
    Ok(())
}

/// Frontend heartbeat — called periodically by `main.js` to signal that
/// the webview is alive (Layer 2). If this stops arriving (3 consecutive
/// missed = 45 s), `is_webview_alive` returns `false` and the next
/// `show_main_window` / tray click will recreate the window.
///
/// Record liveness first. Sample the public run identifier without waiting
/// on lifecycle work. A busy slot skips the hint for this heartbeat.
#[cfg(not(target_os = "macos"))]
#[tauri::command]
#[allow(clippy::needless_pass_by_value)]
fn heartbeat(
    state: tauri::State<WebviewHealth>,
    core: tauri::State<CoreState>,
) -> Option<kernel::commands::SessionHint> {
    state
        .last_heartbeat_ms
        .store(monotonic_ms(), Ordering::Relaxed);
    let _start = core_manager::core::CORE_START_LOCK.try_lock().ok()?;
    let slot = core.0.try_lock().ok()?;
    kernel::commands::SessionHint::sample(&slot)
}

#[cfg(target_os = "macos")]
#[tauri::command]
async fn heartbeat(app: tauri::AppHandle) -> Option<kernel::commands::SessionHint> {
    app.state::<WebviewHealth>()
        .last_heartbeat_ms
        .store(monotonic_ms(), Ordering::Relaxed);
    kernel::commands::SessionHint::heartbeat(&app.state::<CoreState>()).await
}

#[tauri::command]
#[allow(clippy::needless_pass_by_value)]
fn show_main_window(app: tauri::AppHandle, from_startup: Option<bool>) {
    if from_startup == Some(true)
        && app.try_state::<WebviewHealth>().is_some_and(|health| {
            health
                .lock_lifecycle()
                .consume_startup_auto_show_suppression()
        })
    {
        return;
    }
    show_or_recreate_main_window(&app);
}

/// The `"main"` window definition from `tauri.conf.json`, kept hidden so the
/// caller can restore the saved position and size before showing it. The
/// config always carries it; the fallback only mirrors its key properties in
/// case it is ever missing.
fn main_window_config(app: &tauri::AppHandle) -> tauri::utils::config::WindowConfig {
    let mut config = app
        .config()
        .app
        .windows
        .iter()
        .find(|window| window.label == "main")
        .cloned()
        .unwrap_or_else(|| tauri::utils::config::WindowConfig {
            label: "main".into(),
            title: "Zephyr".into(),
            width: 860.0,
            height: 620.0,
            min_width: Some(720.0),
            min_height: Some(540.0),
            decorations: false,
            transparent: true,
            shadow: false,
            center: true,
            ..tauri::utils::config::WindowConfig::default()
        });
    config.visible = false;
    config
}

/// Recreate the main window from the very `"main"` window definition in
/// `tauri.conf.json` that built the first window, so the recreated window is
/// identical to it. A hand-written builder drifted: it left out
/// `"shadow": false`, and because Tauri defaults the shadow on, Windows drew a
/// rectangular 1px frame and drop shadow around the rounded, transparent
/// window every time it was reopened from lightweight mode. It also dropped
/// `additionalBrowserArgs`.
///
/// On Windows, crash recovery (`ProcessFailed` + `BrowserProcessId` tracking)
/// is armed right after `build()` succeeds, with `on_page_load` as fallback
/// if the controller was not yet ready.
pub(crate) fn recreate_main_window(
    app: &tauri::AppHandle,
) -> Result<tauri::WebviewWindow, tauri::Error> {
    #[cfg(target_os = "windows")]
    let arm_state = std::sync::Arc::new(webview_recovery::CrashRecoveryArmState::new());
    #[cfg(target_os = "windows")]
    let arm_state_on_load = std::sync::Arc::clone(&arm_state);

    let window_config = main_window_config(app);
    let window_builder = tauri::WebviewWindowBuilder::from_config(app, &window_config)?
        .on_page_load(move |webview_window, payload| {
            if payload.event() == tauri::webview::PageLoadEvent::Finished {
                #[cfg(target_os = "windows")]
                {
                    if let Err(e) = webview_recovery::arm_crash_recovery_with_state(
                        &webview_window,
                        Some(std::sync::Arc::clone(&arm_state_on_load)),
                    ) {
                        emit_error!(
                            System,
                            SYS_CRASH_RECOVERY_ARM_FAILED,
                            "Failed to arm crash recovery: {e}"
                        );
                    }
                }
                // Reset heartbeat timestamp so Layer 2 doesn't falsely
                // detect the fresh webview as dead during initialisation.
                touch_heartbeat(webview_window.app_handle());
            }
        });

    let window = window_builder.build()?;

    // Arm Windows crash recovery BEFORE touching the heartbeat so the tracked
    // window generation advances first; any concurrent old-generation watchdog
    // or `ProcessFailed` callback holding `TRACKED_BROWSER` then sees the
    // generation mismatch and cannot overwrite this replacement's fresh heartbeat.
    #[cfg(target_os = "windows")]
    {
        windows_window_guard::install_main_window_guard(&window);
        if let Err(e) = webview_recovery::arm_crash_recovery_with_state(&window, Some(arm_state)) {
            emit_warn!(
                System,
                SYS_CRASH_RECOVERY_ARM_FAILED,
                "Immediate crash recovery arming deferred to on_page_load: {e}"
            );
        }
    }

    // Touch heartbeat ONLY after `build()` succeeds (and Windows generation
    // advances): if `build()` errors (e.g. a transient label collision), leaving
    // the `i64::MIN` sentinel intact ensures the next show attempt retries instead
    // of assuming the dead window is alive for the next 45 seconds.
    touch_heartbeat(app);

    // Restore saved window state (position, size, maximized) if available.
    // Called while the window is still invisible to prevent a visual flash
    // from the default position/size before the saved state is applied.
    let _ = window.restore_state(WINDOW_STATE_FLAGS);
    Ok(window)
}

/// Get current system proxy and core status for tray state determination
#[tauri::command]
async fn get_tray_status(app: tauri::AppHandle) -> Result<String, String> {
    // The same live read `get_tray_proxy_status` makes, mapped onto
    // this command's older vocabulary: that command distinguishes a
    // stopped core from a running one, while this one answers
    // "default" for both, for callers that only need the mode. Going
    // through it also means a failed system-proxy read propagates
    // instead of being reported as off, and the read itself runs off
    // the main thread.
    let status = crate::tray::get_tray_proxy_status(app).await?;
    Ok(match status.as_str() {
        "tun" => "tun".to_owned(),
        "sysproxy" => "sysproxy".to_owned(),
        _ => "default".to_owned(),
    })
}

// ---------------------------------------------------------------------------
// S5: Rate-limited wrappers for security-sensitive commands
// ---------------------------------------------------------------------------

#[tauri::command]
async fn rate_limited_send_notification(
    app: tauri::AppHandle,
    state: tauri::State<'_, RateLimiter>,
    title: String,
    body: String,
) -> Result<(), String> {
    rate_limit!(state, "send_notification", 1000);
    os_notification::send_notification(app, title, body)
}

#[tauri::command]
async fn rate_limited_register_shortcut(
    app: tauri::AppHandle,
    rate_limiter: tauri::State<'_, RateLimiter>,
    shortcut_state: tauri::State<'_, global_shortcut::ShortcutRegistry>,
    action: String,
    accelerator: String,
) -> Result<(), String> {
    // Per action: registering several shortcuts in a row (start-up, turning
    // shortcuts back on, moving a key to another action) is not spam. Only a
    // supported action gets a bucket, so made-up names cannot dodge the limit.
    let known = global_shortcut::known_action(&action)
        .ok_or_else(|| format!("Unknown shortcut action '{action}'"))?;
    rate_limit!(rate_limiter, &format!("register_shortcut:{known}"), 500);
    global_shortcut::register_shortcut(app, shortcut_state, action, accelerator)
}

#[tauri::command]
async fn rate_limited_unregister_shortcut(
    app: tauri::AppHandle,
    rate_limiter: tauri::State<'_, RateLimiter>,
    shortcut_state: tauri::State<'_, global_shortcut::ShortcutRegistry>,
    action: String,
) -> Result<(), String> {
    let known = global_shortcut::known_action(&action)
        .ok_or_else(|| format!("Unknown shortcut action '{action}'"))?;
    rate_limit!(rate_limiter, &format!("unregister_shortcut:{known}"), 500);
    global_shortcut::unregister_shortcut(app, shortcut_state, action)
}

/// Frontend log forwarding command.
///
/// Receives log entries from the frontend (console errors, toast
/// notifications, uncaught exceptions, unhandled Promise rejections) and
/// writes them to the app log via `emit_backend_event`.
///
/// The `source` parameter determines the error code:
/// - `"console"`       → `FRONTEND_CONSOLE`      (default)
/// - `"notification"` → `FRONTEND_NOTIFICATION`
/// - `"uncaught"`      → `FRONTEND_UNCAUGHT`
/// - `"rejection"`     → `FRONTEND_REJECTION`
///
/// **No backend-side rate limiting** -- the frontend (`frontend-log.js`)
/// already enforces a comprehensive limiter (50 non-error + 100 error
/// entries per 5 s window with category deduplication). A previous 5 ms
/// minimum-interval limiter here dropped legitimate startup logs that
/// arrived 1-2 ms apart (e.g. `get_settings` then `calling start_core`).
#[tauri::command]
#[allow(clippy::needless_pass_by_value, clippy::unnecessary_wraps)]
fn write_frontend_log(level: String, source: String) -> Result<(), String> {
    use crate::backend_event::codes;
    let code = match source.as_str() {
        "notification" => codes::FRONTEND_NOTIFICATION,
        "uncaught" => codes::FRONTEND_UNCAUGHT,
        "rejection" => codes::FRONTEND_REJECTION,
        _ => codes::FRONTEND_CONSOLE,
    };
    crate::backend_event::write_frontend_log(&level, code);
    Ok(())
}

#[tauri::command]
#[allow(clippy::needless_pass_by_value)]
fn get_app_version() -> String {
    env!("CARGO_PKG_VERSION").to_owned()
}

/// Switch the GLOBAL proxy group selection on behalf of the user.
///
/// Runs the selection change under the restore lock together with the
/// user-change generation bump, so an in-flight fallback restore cannot
/// overwrite the user's choice.
#[tauri::command]
async fn switch_global_node(
    app: tauri::AppHandle,
    window: tauri::WebviewWindow,
    name: String,
    run: kernel::commands::ExpectedRun,
) -> Result<bool, String> {
    use core_manager::core::subscription::{user_switch_global_node, GLOBAL_SWITCH_UNCONFIRMED};
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    let selection =
        kernel::supervisor::federation::Selection::prepare(&app, &window, &run, "GLOBAL", &name)
            .await?;
    kernel::commands::write_bundled(
        app,
        window,
        run,
        GLOBAL_SWITCH_UNCONFIRMED,
        move |owner, controller| {
            speed_test::check_user_selection(owner, "GLOBAL", &name)?;
            #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
            if let Some(guard) = &selection {
                guard.confirm(controller, "GLOBAL", &name)?;
            }
            user_switch_global_node(controller, &name)
        },
    )
    .await
}

#[tauri::command]
#[allow(clippy::needless_pass_by_value)] // Tauri injects State by value.
fn get_core_instance_revision(state: tauri::State<'_, CoreState>) -> u64 {
    backend_event::lock_best_effort(&state.0).instance_revision()
}

/// Switch the proxy mode on behalf of the user.
///
/// Runs the mode change under the restore lock together with the user-mode
/// generation bump, so an in-flight fallback restore cannot overwrite the
/// user's choice.
///
/// With `clear_preference` the stored mode is cleared and the core is set to the
/// mode the next start runs without one (the profile's `mode:`, else `rule`);
/// `mode` is then ignored. Returns the mode applied.
#[tauri::command]
async fn switch_mode(
    app: tauri::AppHandle,
    window: tauri::WebviewWindow,
    run: kernel::commands::ExpectedRun,
    mode: Option<String>,
    global_target: Option<String>,
    rule_carry: Option<kernel::control::RuleCarry>,
    clear_preference: Option<bool>,
) -> Result<String, String> {
    use core_manager::core::subscription::{profile_default_mode, user_switch_mode};
    let clear = clear_preference == Some(true);
    let target = if clear {
        profile_default_mode(&app, &run).await?
    } else {
        mode.ok_or_else(|| "Missing mode".to_owned())?
    };
    kernel::commands::write_bundled(
        app,
        window,
        run,
        "Mode switch outcome is unconfirmed",
        move |owner, controller| {
            use kernel::control::ModeRoute;
            #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
            kernel::supervisor::federation::require_standalone(owner)?;
            let selection = match (
                target.as_str(),
                global_target.as_deref(),
                rule_carry.as_ref(),
            ) {
                ("global", requested, None) => Some(ModeRoute::Global(requested)),
                ("rule", None, carry) => carry.map(ModeRoute::Rule),
                ("direct", None, None) => None,
                _ => return Err("Invalid selection for proxy mode".to_owned()),
            };
            match selection {
                Some(ModeRoute::Global(Some(node))) => {
                    speed_test::check_user_selection(owner, "GLOBAL", node)?;
                }
                Some(ModeRoute::Rule(carry)) => {
                    speed_test::check_user_selection(owner, &carry.group, &carry.target)?;
                }
                _ => {}
            }
            user_switch_mode(owner, controller, &target, selection, clear)?;
            Ok(target)
        },
    )
    .await
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
/// Expose portable mode status to the frontend
#[tauri::command]
fn get_portable_mode() -> bool {
    crate::core_manager::core::core_process::is_portable_mode()
}

/// Expose to the frontend whether this is a Flatpak build, which Flatpak
/// updates: the page then shows that instead of its own update controls.
#[tauri::command]
fn get_flatpak_mode() -> bool {
    crate::core_manager::core::core_process::is_flatpak()
}

/// Set UI scale factor (1.0 = 100%, 1.25 = 125%, etc.)
/// Persists to settings.json and returns the new scale value.
#[tauri::command]
#[allow(clippy::needless_pass_by_value)]
fn set_ui_scale(app: tauri::AppHandle, scale: f64) -> Result<f64, String> {
    if !(0.5..=2.0).contains(&scale) {
        return Err("Scale must be between 0.5 and 2.0".to_owned());
    }
    commit_settings(&app, |s| s.ui_scale = scale)?;
    Ok(scale)
}

// rust-analyzer cannot resolve proc-macro `tauri::generate_context!()` without OUT_DIR at IDE analysis time.
// This is a false positive — cargo build/clippy sets OUT_DIR correctly and compiles fine.
#[allow(rust_analyzer::proc_macro_unresolved)]
pub fn run() {
    #[cfg(target_os = "linux")]
    {
        let has_dri_access = std::fs::read_dir("/dev/dri")
            .map(|entries| {
                entries.flatten().any(|entry| {
                    let path = entry.path();
                    path.file_name()
                        .and_then(|n| n.to_str().map(|s| s.starts_with("render")))
                        .unwrap_or(false)
                        && std::fs::OpenOptions::new()
                            .read(true)
                            .write(true)
                            .open(&path)
                            .is_ok()
                })
            })
            .unwrap_or(false);

        if has_dri_access {
            if std::env::var("WEBKIT_FORCE_COMPOSITING_MODE").is_err() {
                // SAFETY: Called at application startup before any threads are spawned.
                unsafe {
                    std::env::set_var("WEBKIT_FORCE_COMPOSITING_MODE", "1");
                }
            }
        } else if std::env::var("WEBKIT_DISABLE_DMABUF_RENDERER").is_err() {
            // SAFETY: Same as above, single-threaded context.
            unsafe {
                std::env::set_var("WEBKIT_DISABLE_DMABUF_RENDERER", "1");
            }
        }

        if (std::env::var("WAYLAND_DISPLAY").is_ok()
            || std::env::var("XDG_SESSION_TYPE").as_deref() == Ok("wayland"))
            && std::env::var("GDK_BACKEND").is_err()
        {
            // SAFETY: Same as above, single-threaded context.
            unsafe {
                std::env::set_var("GDK_BACKEND", "wayland,x11");
            }
        }

        // WebKitGTK helper process discovery (WebKitNetworkProcess,
        // WebKitWebProcess, WebKitGPUProcess) is handled at packaging time,
        // not at runtime.  Four load-bearing steps, none removable:
        //
        //   1. Bundle helpers inside AppDir at PKGLIBEXECDIR path
        //      (scripts/linuxdeploy-plugin-gtk.sh)
        //   2. Binary-patch libwebkit2gtk-4.1.so: absolute PKGLIBEXECDIR →
        //      equal-length relative path (././/lib/...)
        //   3. An apprun-hooks script enforces cd "$APPDIR/usr" before
        //      AppRun.wrapped executes (linuxdeploy's shell wrapper does
        //      not guarantee chdir on its own)
        //   4. Relative path resolves from cwd=$APPDIR/usr to
        //      $APPDIR/usr/lib/.../webkit2gtk-4.1/ inside the bundle
        //
        // The patched path is intentionally relative to the cwd established
        // by the bundled AppRun, NOT to $APPDIR or any generic mount root.
        //
        // - deb/rpm: the distro package manager installs helpers at the native
        //   PKGLIBEXECDIR, which is correct by construction.
        //
        // WEBKIT_EXEC_PATH is NOT set because it is gated behind
        // ENABLE(DEVELOPER_MODE) in ProcessExecutablePathGLib.cpp and has no
        // effect on release builds (which Ubuntu/Fedora packages use).
    }

    // Setup panic hook to cleanup child processes
    let default_panic = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        emit_error!(
            Core,
            CORE_CRASHED,
            "Application panicked, cleaning up child processes..."
        );
        crate::kernel::supervisor::Supervisor::terminate_owned();
        default_panic(info);
    }));

    // Flag to distinguish "user explicitly quit" from "window destroyed by lightweight mode".
    // When true, ExitRequested should NOT be prevented.
    let explicit_exit = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let explicit_exit_run = Arc::clone(&explicit_exit);

    let mut builder = tauri::Builder::default()
        .manage(ExplicitExitFlag(Arc::clone(&explicit_exit)))
        .on_page_load(|webview, payload| {
            // A reloaded main renderer never runs the old page's release, so a
            // tray TUN claim it held would block every later toggle.
            if webview.label() == "main"
                && payload.event() == tauri::webview::PageLoadEvent::Started
            {
                clear_tray_owner(None);
            }
        });

    #[cfg(desktop)]
    {
        // Skip autostart plugin in portable mode (path is not fixed)
        if !crate::core_manager::core::core_process::is_portable_mode() {
            builder = builder.plugin(AutostartBuilder::new().build());
        }
    }

    builder = builder
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_global_shortcut::Builder::new().build())
        .plugin(tauri_plugin_notification::init())
        .plugin(
            tauri_plugin_window_state::Builder::default()
                .with_state_flags(WINDOW_STATE_FLAGS)
                .build(),
        );

    // Single instance detection.
    // Debug builds take the guard too: `tauri dev` shares the installed app's
    // identifier, so a dev launch next to a running Zephyr would share its
    // settings, profiles, `core/run_config.yaml` and log file. The two could reload each
    // other's profile into their cores. Quit the installed app to run dev.
    #[cfg(desktop)]
    {
        // While Zephyr runs elevated the plugin can't see it from here.
        #[cfg(target_os = "windows")]
        elevation::forward_to_elevated_instance();
        builder = builder.plugin(tauri_plugin_single_instance::init(|app, args, _cwd| {
            if app.try_state::<StartupPolicy>().is_none() {
                return;
            }
            // Focus the existing window, or recreate it if the webview is dead.
            show_or_recreate_main_window(app);
            for arg in args.into_iter().filter(|arg| deep_link::is_deep_link(arg)) {
                deep_link::emit_deep_link(app, &arg);
            }
        }));
    }

    builder = builder
        .manage(CoreState(Mutex::new(CoreData::new())))
        .manage(kernel::install::Installations::default())
        .manage(kernel::prepared::Previews::default())
        .manage(kernel::prepared::native::startup::Startup::default())
        .manage(TrayState::default())
        .manage(RateLimiter::new())
        .manage(ShortcutRegistry::default())
        .manage(WebviewHealth::default())
        .setup(|app| {
            backend_event::init_app_handle(app.handle());
            kernel::supervisor::Supervisor::install(app.handle());
            core_event_bridge::install_core_event_bridge();

            // Set AppUserModelId on Windows so notifications show "Zephyr" instead of "Windows PowerShell"
            #[cfg(target_os = "windows")]
            {
                use std::ffi::OsStr;
                use std::os::windows::ffi::OsStrExt as _;
                let app_id: Vec<u16> = OsStr::new("com.zephyr.desktop")
                    .encode_wide()
                    .chain(std::iter::once(0))
                    .collect();
                // SAFETY: SetCurrentProcessExplicitAppUserModelID is a Windows API that
                // takes a null-terminated wide string pointer. app_id is constructed with
                // a trailing zero via .chain(std::iter::once(0)), so it is valid.
                unsafe {
                    windows_sys::Win32::UI::Shell::SetCurrentProcessExplicitAppUserModelID(
                        app_id.as_ptr(),
                    );
                }
            }

            let paths = ensure_app_storage(app.handle())?;
            // Initialize redaction paths for error message sanitization
            backend_event::init_redact_paths(
                paths.core_dir.to_str().unwrap_or(""),
                paths.profiles_dir.to_str().unwrap_or(""),
            );
            // Initialize TUN mode flag from config (before tray init so icon is correct)
            let _ = init_tun_mode_from_config(app.handle());
            let config_dir = paths.app_data_dir;
            // First-run defaults cannot authorize decrypting existing profiles.
            let settings_authoritative = app.state::<StartupPolicy>().authoritative;

            // Move an older install's Run entry onto the logon task.
            #[cfg(target_os = "windows")]
            {
                if !crate::core_manager::core::core_process::is_portable_mode() {
                    let autostart_setting = app
                        .state::<SettingsState>()
                        .0
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .autostart;
                    autostart::migrate_at_startup(app.handle(), autostart_setting);
                }
            }

            // Initialize app log writer if log persistence is enabled
            {
                use core_manager::core::log_writer::{cleanup_old_logs, LogSource};
                let settings_state = app.state::<SettingsState>();
                let guard = settings_state
                    .0
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let retention_days = guard.log_retention_days;
                if guard.log_app_enabled {
                    let root = config_dir.clone();
                    std::thread::spawn(move || cleanup_old_logs(&root, LogSource::App, retention_days));
                    backend_event::init_app_log_writer(config_dir.clone(), guard.log_max_file_mb);
                }
                if guard.log_core_enabled {
                    let root = config_dir.clone();
                    std::thread::spawn(move || cleanup_old_logs(&root, LogSource::Core, retention_days));
                    core_manager::core::LOG_CORE_ENABLED
                        .store(true, std::sync::atomic::Ordering::Relaxed);
                }
                // Also with core logging off: turning it on later only sets
                // the enabled flag, and must find the saved size limit.
                core_manager::core::LOG_MAX_FILE_MB
                    .store(guard.log_max_file_mb, std::sync::atomic::Ordering::Relaxed);
            }
            // Clean up ephemeral core logs left behind by previous sessions under
            // `logs/core/runtime/` (skips files owned by the current PID).
            {
                let runtime_cleanup_root = config_dir;
                std::thread::spawn(move || {
                    core_manager::core::core_process::cleanup_stale_runtime_core_logs(
                        &runtime_cleanup_root,
                    );
                });
            }
            // The single-instance plugin's window exists by now.
            #[cfg(target_os = "windows")]
            crate::elevation::allow_forwarding_from_unelevated();

            // `patch_settings` persists `encrypt_configs` before it transforms the
            // profiles, so a crash or a failed write in that batch leaves files in
            // the opposite state to the setting (plaintext under `true`, encrypted
            // under `false`). Finish the batch on every start in whichever
            // direction the setting points: both batches skip files already in
            // the target state, so this is a cheap no-op once they agree.
            // Skipped when settings.json could not be read: the in-memory default
            // (`encrypt_configs: false`) would otherwise decrypt every profile to
            // plaintext while the file on disk may still say `true`.
            if settings_authoritative {
                let profiles_dir = paths.profiles_dir;
                let app_handle = app.handle().clone();
                std::thread::spawn(move || {
                    let transform_guard = lock_profile_transform();
                    // Read under the transform lock, as `patch_settings` does, so a
                    // concurrent toggle cannot be undone by a stale value.
                    let encrypt = crate::core_manager::core::crypto::authoritative_encrypt_configs(
                        &app_handle,
                    );
                    // Same rule as `patch_settings`: a session-only key is gone at
                    // the next start, so encrypting with it would make every
                    // plaintext profile unrecoverable. Decrypting carries no
                    // such risk.
                    if encrypt && !is_machine_key_persisted() {
                        drop(transform_guard);
                        emit_warn!(
                            Config,
                            CONFIG_ENCRYPT_FAILED,
                            "Skipped startup profile encryption: the machine key is not persisted"
                        );
                        return;
                    }
                    let result = if encrypt {
                        encrypt_all_profiles(&profiles_dir)
                    } else {
                        // Startup reconciliation never sanitizes
                        // (`None`), so the refused list is always
                        // empty; only the error matters.
                        decrypt_all_profiles(&profiles_dir, None).0
                    };
                    drop(transform_guard);
                    if let Err(e) = result {
                        emit_warn!(
                            Config,
                            CONFIG_ENCRYPT_FAILED,
                            "Failed to reconcile profile encryption at startup: {e}"
                        );
                    }
                });
            }

            // Initialize Prism Engine extension
            app.manage(prism::PrismState::new(app.handle()));
            prism::start_rule_updates(app.handle().clone());
            kernel::prepared::native::startup::begin(app.handle(), settings_authoritative);

            // Start subscription auto-update scheduler (each sub has its own interval in metadata)
            let scheduler_state = start_scheduler(app.handle().clone());
            app.manage(scheduler_state);

            // Start Network Change Coordinator (SSID/interface monitoring & single-flight auto-apply)
            #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
            core_manager::core::resume::install(app.handle());
            let coordinator_handle = network_coordinator::start_coordinator(app.handle());
            app.manage(coordinator_handle);

            // Init Tray using the new tray module
            init_tray(app.handle())?;

            // Keep the tray icon's idle glyph in step with the Windows
            // taskbar colour mode even while the main window is hidden
            // or destroyed, when no window event can fire for it. Started
            // only now, because the refresh reads SettingsState and the
            // tray, and neither exists before this point.
            #[cfg(target_os = "windows")]
            crate::tray::watch_windows_taskbar_theme(app.handle().clone());

            // Handle deep link URLs from command-line arguments
            // (protocol associations on Windows/macOS pass URLs via argv)
            deep_link::handle_cli_deep_links(app.handle());
            #[cfg(target_os = "macos")]
            APP_READY.store(true, Ordering::Release);

            // Arm Layer 1 crash recovery for the initial window (created by
            // tauri.conf.json). `recreate_main_window` arms it via `on_page_load`,
            // but the initial window bypasses that path.
            #[cfg(target_os = "windows")]
            {
                windows_window_guard::install_session_shutdown_watcher(app.handle());
                if let Some(window) = app.get_webview_window("main") {
                    windows_window_guard::install_main_window_guard(&window);
                    if let Err(e) = webview_recovery::arm_crash_recovery(&window) {
                        emit_error!(
                            System,
                            SYS_CRASH_RECOVERY_ARM_INITIAL,
                            "Failed to arm crash recovery for initial window: {e}"
                        );
                    }
                }
            }

            Ok(())
        })
        .on_window_event(move |window, event| {
            #[allow(clippy::wildcard_enum_match_arm)]
            match event {
                tauri::WindowEvent::CloseRequested { api, .. } => {
                    let settings_state = window.state::<SettingsState>();
                    let (close_to_tray, lightweight_mode) = match settings_state.0.try_lock() {
                        Ok(guard) => (guard.close_to_tray, guard.lightweight_mode),
                        Err(std::sync::TryLockError::Poisoned(error)) => {
                            let guard = error.into_inner();
                            (guard.close_to_tray, guard.lightweight_mode)
                        }
                        // Do not block the message pump on a concurrent disk write.
                        Err(std::sync::TryLockError::WouldBlock) => (true, false),
                    };

                    if close_to_tray {
                        api.prevent_close();
                        // An update still running in the page keeps it alive.
                        if lightweight_mode && !updater::keep_webview_on_close() {
                            // Lightweight mode: destroy the WebView to free memory.
                            // The app stays alive in the tray because we prevent
                            // exit on ExitRequested. Tray click recreates the window.
                            let is_main = window.label() == "main";
                            let destroy_seq = if is_main {
                                speed_test::speed_test_cancel(None);
                                speed_test::lookup_exit_ip_cancel();
                                window
                                    .app_handle()
                                    .try_state::<WebviewHealth>()
                                    .map(|health| health.lock_lifecycle().begin_lightweight_destroy())
                            } else {
                                None
                            };
                            // Arm before dispatch: native teardown can stall inside destroy().
                            if let Some(seq) = destroy_seq {
                                spawn_lightweight_destroy_watchdog(window.app_handle(), seq);
                            }
                            if window.destroy().is_err() && is_main {
                                let should_show = window
                                    .app_handle()
                                    .try_state::<WebviewHealth>()
                                    .is_some_and(|health| {
                                        let mut lifecycle = health.lock_lifecycle();
                                        lifecycle.lightweight_destroying
                                            && Some(lifecycle.lightweight_destroy_seq) == destroy_seq
                                            && lifecycle.abort_lightweight_destroy()
                                    });
                                if should_show {
                                    show_or_recreate_main_window(window.app_handle());
                                }
                            }
                        } else {
                            let _ = window.hide();
                        }
                    } else {
                        // User explicitly wants to quit
                        explicit_exit.store(true, std::sync::atomic::Ordering::SeqCst);
                        // A quit is a user stop from here on, as in
                        // `RunEvent::Exit`: no waiting restart starts a core
                        // after this kill.
                        let _user_stop = core_manager::core::core_process::note_user_stop();
                        let app = window.app_handle();
                        if let Some(coordinator) =
                            app.try_state::<network_coordinator::NetworkCoordinatorHandle>()
                        {
                            coordinator.shutdown();
                        }
                        core_manager::core::core_process::kill_cores_on_exit(app);
                        let _ = clear_sys_proxy(app);
                        app.cleanup_before_exit();
                        app.exit(0);
                    }
                }
                tauri::WindowEvent::Destroyed => {
                    if window.label() == "main" {
                        let app = window.app_handle();
                        let main_absent = app.get_webview_window("main").is_none();
                        #[cfg(target_os = "windows")]
                        {
                            let destroyed_hwnd = window.hwnd().map_or(0, |h| h.0 as isize);
                            webview_recovery::clear_tracked_window_for_hwnd(
                                destroyed_hwnd,
                                main_absent,
                            );
                        }
                        notify_main_window_destroyed(app);
                        // Release the destroyed renderer's tray claim even when a
                        // replacement `main` registered first; it cannot claim
                        // past a stale owner.
                        clear_tray_owner(None);
                        if main_absent {
                            let outcome = app
                                .try_state::<WebviewHealth>()
                                .map_or(DestroyOutcome::NormalTeardown, |health| {
                                    health.lock_lifecycle().on_main_window_destroyed()
                                });
                            match outcome {
                                DestroyOutcome::HandledByActiveReconstruct => {}
                                DestroyOutcome::Recreate { show_after } => {
                                    speed_test::speed_test_cancel(None);
                                    speed_test::lookup_exit_ip_cancel();
                                    invalidate_heartbeat(app);
                                    schedule_main_window_recreation(app, show_after);
                                }
                                DestroyOutcome::NormalTeardown => {
                                    speed_test::speed_test_cancel(None);
                                    speed_test::lookup_exit_ip_cancel();
                                    invalidate_heartbeat(app);
                                    crate::prism::spawn_runtime_dns_restore(app);
                                }
                            }
                        }
                    }
                }
                // Only Windows picks the idle tray glyph by colour mode
                // (macOS uses a template image the system re-tints itself,
                // Linux does not depend on the theme). The status lookup
                // can shell out to system tools, so it runs off the main
                // thread.
                #[cfg(target_os = "windows")]
                tauri::WindowEvent::ThemeChanged(_) if window.label() == "main" => {
                    let app = window.app_handle().clone();
                    tauri::async_runtime::spawn_blocking(move || {
                        crate::tray::refresh_tray_icon(&app);
                    });
                }
                // Changing only the taskbar colour mode in Windows
                // Settings updates `SystemUsesLightTheme` without changing
                // the app colour mode the window reports, so no
                // ThemeChanged fires for it. That Settings visit takes
                // focus away from the main window; re-check the glyph when
                // the window regains focus.
                tauri::WindowEvent::Focused(true) if window.label() == "main" => {
                    // Reopened: a lightweight-mode close the update hold
                    // turned into a hide no longer stands, so a later hide
                    // (the global shortcut) is not released as that close.
                    updater::window_reopened();
                    #[cfg(target_os = "windows")]
                    {
                        let app = window.app_handle().clone();
                        tauri::async_runtime::spawn_blocking(move || {
                            crate::tray::refresh_tray_icon(&app);
                        });
                    }
                }
                tauri::WindowEvent::DragDrop(tauri::DragDropEvent::Drop { paths, .. }) => {
                    // Off the main thread: the save waits on the
                    // profile-transform lock, which an encryption batch holds
                    // while it rewrites every profile.
                    let app_handle = window.app_handle().clone();
                    let dropped = paths.clone();
                    tauri::async_runtime::spawn_blocking(move || {
                        let app = &app_handle;
                        match core_manager::ensure_app_storage(app) {
                            Err(error) => {
                                emit_warn!(
                                    Config,
                                    CONFIG_SAVE_FAILED,
                                    "Dropped profiles were not imported: {error}"
                                );
                            }
                            Ok(storage_paths) => {
                            let mut imported_count = 0;
                            for path in &dropped {
                                let Some(file_name) = path.file_name().and_then(|n| n.to_str())
                                else {
                                    // A supported file whose name is not UTF-8 cannot
                                    // name a profile; say so instead of skipping it.
                                    let supported = path
                                        .extension()
                                        .and_then(|ext| ext.to_str())
                                        .and_then(|ext| {
                                            core_manager::core::subscription::dropped_profile_extension(
                                                &format!("profile.{ext}"),
                                            )
                                        })
                                        .is_some();
                                    if supported {
                                        emit_warn!(
                                            Config,
                                            CONFIG_SAVE_FAILED,
                                            "Dropped profile {} was not imported: its file name is not valid UTF-8",
                                            path.to_string_lossy()
                                        );
                                    }
                                    continue;
                                };
                                // Only YAML files and Clash configs saved as JSON are
                                // taken; one that cannot be read or does not parse is
                                // skipped with a warning. Other files are not read at
                                // all.
                                if core_manager::core::subscription::dropped_profile_extension(
                                    file_name,
                                )
                                .is_none()
                                {
                                    continue;
                                }
                                let Some(content) =
                                    core_manager::core::subscription::read_dropped_profile(path)
                                else {
                                    emit_warn!(
                                        Config,
                                        CONFIG_PARSE_FAILED,
                                        "Dropped profile {file_name} was not imported: it is not a readable UTF-8 text file, or it is larger than the size limit"
                                    );
                                    continue;
                                };
                                let Some((profile_name, sanitized_content)) =
                                    core_manager::core::subscription::dropped_profile_import(
                                        file_name, &content,
                                    )
                                else {
                                    emit_warn!(
                                        Config,
                                        CONFIG_PARSE_FAILED,
                                        "Dropped profile {file_name} was not imported: it is not a YAML mapping or a JSON Clash config"
                                    );
                                    continue;
                                };
                                // Sanitize file name to prevent path traversal.
                                // The name must also survive a second pass
                                // unchanged, as the profile list and the editor
                                // sanitize it again (`a%252520.json` would be
                                // saved as `a%20.yaml` and opened as `a .yaml`).
                                let Some(safe_name) =
                                    core_manager::core::subscription::stable_profile_file_name(
                                        profile_name,
                                    )
                                else {
                                    emit_warn!(
                                        Config,
                                        CONFIG_SAVE_FAILED,
                                        "Dropped profile {file_name} was not imported: its name cannot be used as a profile file name"
                                    );
                                    continue;
                                };
                                // A drop adds a profile: a taken or reserved
                                // name gets a free `-{n}` variant. The name is
                                // chosen and written under one hold of the
                                // profile-transform lock, so two drops at once
                                // cannot both take the same free name.
                                let transform_guard = crate::lock_profile_transform();
                                let target_path = storage_paths.profiles_dir.join(
                                    core_manager::core::subscription::dropped_profile_file_name(
                                        &storage_paths.profiles_dir,
                                        &safe_name,
                                    ),
                                );
                                // Validate path stays within profiles dir
                                if let Err(error) =
                                    zephyr_core::config::sanitizer::validate_path_within_dir(
                                        &target_path,
                                        &storage_paths.profiles_dir,
                                    )
                                {
                                    emit_warn!(
                                        Config,
                                        CONFIG_SAVE_FAILED,
                                        "Dropped profile {file_name} was not imported: {error}"
                                    );
                                    continue;
                                }
                                let target_name = target_path
                                    .file_name()
                                    .and_then(|n| n.to_str())
                                    .unwrap_or_default()
                                    .to_owned();
                                let saved = core_manager::core::subscription::save_dropped_profile(
                                    &storage_paths,
                                    &target_path,
                                    &target_name,
                                    &sanitized_content,
                                    core_manager::core::crypto::authoritative_encrypt_configs(app),
                                );
                                drop(transform_guard);
                                match saved {
                                    Ok(()) => imported_count += 1,
                                    Err(error) => {
                                        emit_warn!(
                                            Config,
                                            CONFIG_SAVE_FAILED,
                                            "Dropped profile {target_name} was not imported: {error}"
                                        );
                                    }
                                }
                            }
                            if imported_count > 0 {
                                crate::backend_event::emit_to_main(
                                    app,
                                    "profiles-imported",
                                    imported_count,
                                );
                            }
                            }
                        }
                    });
                }
                _ => {}
            }
        })
        .invoke_handler(tauri::generate_handler![
            get_third_party_licenses,
            autostart::autostart_enable,
            autostart::autostart_disable,
            autostart::autostart_is_enabled,
            runtime_dns::apply_runtime_dns,
            runtime_dns::runtime_dns_ready,
            runtime_dns::read_confirmed_tunnels,
            runtime_dns::switch_proxy_node,
            speed_test::speed_test_port,
            speed_test::speed_test_generation,
            speed_test::speed_test_ready_generation,
            speed_test::speed_test_group_owned,
            speed_test::speed_test_select_node,
            speed_test::speed_test_cancel,
            speed_test::speed_test_download,
            speed_test::lookup_exit_ip,
            speed_test::unlock_check,
            speed_test::unlock_check_cancel,
            speed_test::unlock_check_generation,
            speed_test::commands::lookup_exit_ip_cancel,
            get_portable_mode,
            service_mode::get_tun_service_status,
            find_reserved_core_arg,
            service_mode::install_tun_service,
            service_mode::uninstall_tun_service,
            get_flatpak_mode,
            set_ui_scale,
            kernel::commands::get_kernel_info,
            kernel::prepared::native::startup::release_disconnect_requirement,
            kernel::prepared::native::startup::restore_disconnect_protection,
            kernel::prepared::native::startup::accept_ordinary_start,
            core_manager::core::kernel_preference::set_kernel_preference,
            kernel::commands::get_kernel_session,
            kernel::commands::balancer::kernel_balancer,
            kernel::prepared::kernel_refresh,
            kernel::install::list_kernels,
            kernel::install::check_kernel_update,
            kernel::install::install_kernel,
            kernel::install::cancel_kernel_install,
            kernel::install::uninstall_kernel,
            kernel::prepared::check::preflight_kernel,
            kernel::prepared::probe_kernel,
            kernel::prepared::preview_native_kernel,
            kernel::prepared::preflight_native_kernel,
            kernel::prepared::diagnostics::kernel_diagnostics,
            kernel::prepared::native::activate_native_kernel,
            kernel::prepared::switch_kernel,
            kernel::prepared::undo_kernel_switch,
            kernel::prepared::activate_kernel_profile,
            kernel::prepared::switch_bundled_tun,
            kernel::prepared::cancel_kernel_preflight,
            start_core,
            stop_core,
            list_configs,
            core_manager::core::config_manager::analyze_profile_kernels,
            update_config_url,
            update_subscription_interval,
            update_subscription_ua,
            update_subscription_fetch_as,
            update_subscription_private_network,
            download_sub,
            download_sub_batch,
            delete_config,
            rename_config,
            get_latest_version,
            update_core,
            end_update_hold,
            set_page_busy,
            enable_sysproxy,
            disable_sysproxy,
            get_sys_proxy,
            has_sysproxy_ownership,
            is_sysproxy_owned_active,
            restore_sys_proxy,
            get_settings,
            save_settings,
            patch_settings,
            update_proxy_selection,
            update_primary_group_preference,
            update_subscription_user_agent,
            update_last_config,
            get_core_version,
            get_core_uptime,
            get_core_instance_revision,
            exempt_uwp_apps,
            process_icon::get_process_icon,
            read_config_file,
            write_config_file,
            open_config_folder,
            open_log_folder,
            export_logs,
            show_main_window,
            change_tray_icon,
            get_tray_status,
            update_tray_full_menu,
            read_config,
            update_config,
            update_geo_data,
            get_latest_client_versions,
            get_latest_client_version,
            update_client,
            notices::fetch_notices,
            fetch_text,
            core_manager::core::tun_manager::restart_core_as_root_cmd,
            set_tun_enabled,
            core_manager::core::tun_manager::apply_runtime_tun,
            core_manager::core::tun_manager::record_tun_enabled,
            core_manager::core::tun_manager::reset_hosted_tun,
            kill_all_mihomo_as_root_cmd,
            disable_tun_cmd,
            grant_linux_tun_permission,
            elevation::is_process_elevated,
            deep_link::take_pending_deep_links,
            core_manager::core::tun_manager::apply_windows_tcp_optimizations,
            // Network Optimization commands
            core_manager::core::network_optim::apply_network_optimizations,
            core_manager::core::network_optim::revert_network_optimizations,
            core_manager::core::network_optim::check_network_optimizations_status,
            // Re-export tray commands
            tray::get_tray_menu_state,
            tray::set_tray_menu_state,
            tray::get_tray_proxy_status,
            tray::get_tray_icon_mode,
            tray::update_tray_toggle_states,
            // Core commands — full path required for generate_handler! macro (__cmd_ symbol resolution)
            core_manager::core::crypto::is_machine_key_persisted,
            claim_tray_tun,
            release_tun_toggle,
            core_manager::core::core_log::read_core_log,
            // Global shortcut commands (rate-limited wrappers)
            rate_limited_register_shortcut,
            rate_limited_unregister_shortcut,
            // Backup & restore
            backup::export_backup,
            backup::import_backup,
            // OS notification command (rate-limited wrapper)
            rate_limited_send_notification,
            get_app_version,
            switch_global_node,
            switch_mode,
            heartbeat,
            write_frontend_log,
            // Prism Engine commands
            prism::prism_apply,
            prism::prism_status,
            prism::prism_list_rules,
            prism::prism_preview_rules,
            prism::prism_get_last_trace,
            prism::prism_is_prism_rule,
            prism::prism_insert_rule,
            prism::prism_insert_rule_available,
            prism::prism_insert_rule_str,
            prism::prism_toggle_group,
            prism::prism_trace_report,
            prism::prism_trace_report_text,
            prism::prism_validate_config,
            prism::prism_list_profiles,
            prism::prism_get_core_info,
            prism::prism_start_watching,
            prism::prism_stop_watching,
            prism::prism_is_watching,
            prism::prism_get_stats,
            prism::prism_read_raw_profile,
            prism::prism_rebuild,
            // Rule Library (R2) commands
            prism::open_prism_folder,
            prism::rule_list,
            prism::rule_read,
            prism::rule_create,
            prism::rule_update,
            prism::rule_delete,
            prism::rule_rename,
            prism::rule_extract_from_profile,
            prism::rule_import_text,
            prism::rule_import_file,
            prism::rule_import_url,
            prism::rule_subscribe,
            prism::rule_refresh,
            prism::rule_unsubscribe,
            prism::rule_set_interval,
            prism::rule_group_list,
            prism::rule_group_create,
            prism::rule_group_rename,
            prism::rule_group_delete,
            prism::rule_group_move,
            prism::rule_get_auto_apply,
            prism::rule_set_auto_apply,
            // Plugin System commands
            prism::plugin_discover,
            prism::plugin_load,
            prism::plugin_unload,
            prism::plugin_enable,
            prism::plugin_delete,
            prism::plugin_list_loaded,
            // Script Engine commands
            prism::script_execute,
            prism::script_validate,
            prism::script_execute_write,
            // Override System commands
            prism::override_list,
            prism::override_create,
            prism::override_update,
            prism::override_delete,
            prism::override_get_content,
            prism::override_set_content,
            prism::override_reorder,
            prism::override_toggle,
            prism::override_test,
            prism::override_refresh_remote,
            prism::override_apply_all,
            prism::override_export,
            prism::override_import,
            // Smart Proxy Selector commands
            prism::smart_score,
            prism::smart_config,
            prism::smart_config_save,
            prism::smart_next_interval,
            prism::smart_rank,
            prism::smart_select_best,
            prism::smart_clear_history,
            // Smart additional
            prism::smart_score_at,
            prism::smart_validate_config,
            prism::smart_scheduler_config,
            core_manager::core::subscription_scheduler::get_scheduler_status,
            core_manager::core::subscription_scheduler::trigger_auto_update,
            prism::smart_trim_history,
            // Failover
            prism::failover_report,
            prism::failover_get_policy,
            prism::failover_set_policy,
            prism::failover_failure_count,
            prism::failover_reset,
            // KvStore
            prism::kv_get,
            prism::kv_set,
            prism::kv_delete,
            prism::kv_keys,
            // Trace advanced
            prism::trace_statistics,
            prism::trace_filter_by_source,
            // Plugin additional
            prism::plugin_execute_hook,
            prism::plugin_list_hooks,
            prism::plugin_check_permission,
            prism::plugin_execute,
            prism::plugin_list_permissions,
            // Script additional
            prism::script_get_sandbox,
            prism::script_set_sandbox,
            prism::script_get_limits,
            prism::script_set_limits,
            prism::script_grant_plugin,
            prism::script_revoke_plugin,
            prism::script_check_plugin_permission,
            prism::script_is_sandbox_safe,
            // Network Coordinator commands
            network_coordinator::get_network_state,
            network_coordinator::notify_network_change,
        ]);

    #[allow(clippy::expect_used)]
    let app = builder
        .build(tauri::generate_context!())
        .expect("error while building tauri application");

    let paths = loop {
        match core_manager::resolve_app_paths(app.handle()) {
            Ok(paths) => break paths,
            Err(_)
                if retry_settings(
                    "Cannot locate the Zephyr data directory. Check permissions.",
                ) => {}
            Err(_) => return,
        }
    };
    let settings_file = paths.app_data_dir.join("settings.json");
    let Some((policy, settings)) = admit_startup(&settings_file, retry_settings) else {
        return;
    };
    let migrated = migrate_settings(settings, &settings_file);
    app.manage(SettingsState(Arc::new(Mutex::new(migrated))));
    app.manage(policy);

    app.run(move |handle, event| {
        match event {
            tauri::RunEvent::ExitRequested { api, .. } => {
                // Prevent the app from exiting when all windows are closed
                // (lightweight mode destroys the WebView, close-to-tray hides it).
                // Only allow exit when the user explicitly quits (tray "Quit" or
                // close button with close_to_tray disabled).
                if !explicit_exit_run.load(std::sync::atomic::Ordering::SeqCst) {
                    api.prevent_exit();
                }
            }
            tauri::RunEvent::Exit => {
                // Signal scheduler and network coordinator to shutdown gracefully
                if let Some(scheduler_state) = handle
                    .try_state::<Arc<core_manager::core::subscription_scheduler::SchedulerState>>()
                {
                    scheduler_state.shutdown();
                }
                if let Some(coordinator) =
                    handle.try_state::<network_coordinator::NetworkCoordinatorHandle>()
                {
                    coordinator.shutdown();
                }
                // Quitting is a stop the user asked for, however the quit came
                // (the tray and the window close count their own as well): a
                // background restart waiting for the start lock (a resume
                // check) then starts no core after the one below is killed.
                let _user_stop = core_manager::core::core_process::note_user_stop();
                // Windows also ends the session this way (sign-out, shutdown,
                // restart): the system proxy is turned off before the core
                // goes, or it stays on toward a closed port until Zephyr runs
                // again. Zephyr keeps owning it, so the next start turns it
                // back on. An explicit quit already handled the proxy. Set the
                // flag first so an in-flight restore cannot turn it back on.
                #[cfg(target_os = "windows")]
                {
                    webview_recovery::stop_watchdog();
                    let explicit = handle
                        .try_state::<ExplicitExitFlag>()
                        .is_some_and(|flag| flag.0.swap(true, std::sync::atomic::Ordering::SeqCst));
                    if !explicit {
                        if let Err(e) = sys_proxy::suspend_sys_proxy(handle) {
                            emit_warn!(
                                System,
                                SYS_PROXY_FAILED,
                                "Failed to turn off system proxy on exit: {e}"
                            );
                        }
                    }
                }
                core_manager::core::core_process::kill_cores_on_exit(handle);
                // Clean up only this app's managed core (root- and user-owned):
                // an unrelated root mihomo service must survive the app exit.
                // Prefer the executable recorded when the root core was started
                // (the binary may have been replaced or removed since), falling
                // back to the current managed path.
                //
                // Gate on the executable-confirmed set only: at quit there is no
                // later start that would benefit from cleaning up a core launched
                // by an older app version, while an unverified legacy candidate
                // (a foreign root core) would put an administrator dialog — up to
                // 30s of blocking — in front of the user for a process this script
                // would refuse to kill anyway.
                //
                // macOS only: a root core is a macOS concept here. The path
                // comes from `managed_core_exe_path`, which prefers the recorded
                // root-core executable and otherwise resolves the install path
                // without creating storage or migrating legacy assets, so a
                // failing migration cannot make exit skip a leftover root core.
                #[cfg(target_os = "macos")]
                {
                    // An authorization still waiting for the password ends
                    // first: entered after the quit, it would start a root
                    // core nothing manages.
                    core_manager::core::tun_manager::cancel_pending_root_start();
                    let root_core_exe =
                        core_manager::core::core_process::managed_core_exe_path(handle);
                    if core_manager::core::tun_manager::has_confirmed_root_mihomo(
                        root_core_exe.as_deref(),
                    ) {
                        let _ = core_manager::core::tun_manager::kill_managed_root_mihomo_as_root(
                            root_core_exe.as_deref(),
                        );
                    }
                }
            }
            tauri::RunEvent::Resumed => {
                crate::kernel::supervisor::network::invalidate();
                handle_system_resume(handle);
            }
            // macOS hands `clash://` links to the running app (or to the one
            // it is launching) as an Apple event rather than as arguments.
            #[cfg(target_os = "macos")]
            tauri::RunEvent::Opened { urls } => {
                let mut opened = false;
                for url in urls
                    .iter()
                    .filter(|url| deep_link::is_deep_link(url.as_str()))
                {
                    deep_link::emit_deep_link(handle, url.as_str());
                    opened = true;
                }
                // A link that launches Zephyr can arrive before setup has
                // run (AppKit hands it over before it finishes launching), when
                // `"main"` does not exist yet only because setup will create
                // it: "recreating" it then would race setup's window. The page
                // shows the window itself when it takes the link.
                if opened && APP_READY.load(Ordering::Acquire) {
                    show_or_recreate_main_window(handle);
                }
            }
            tauri::RunEvent::Ready
            | tauri::RunEvent::MainEventsCleared
            | tauri::RunEvent::WindowEvent { .. }
            | tauri::RunEvent::WebviewEvent { .. }
            | tauri::RunEvent::MenuEvent(_)
            | tauri::RunEvent::TrayIconEvent(_)
            | _ => {}
        }
    });
}

/// Notify the coordinator separately from the generation-bound health check.
fn handle_system_resume(app: &tauri::AppHandle) {
    // Notify Network Change Coordinator that system woke from sleep.
    // Use try_notify (non-blocking) so a full channel cannot delay the
    // subsequent resume health check.
    if let Some(coordinator) = app.try_state::<network_coordinator::NetworkCoordinatorHandle>() {
        if !coordinator.is_shutdown() {
            if let Err(err) =
                coordinator.try_notify(network_coordinator::NetworkChangeReason::Resume)
            {
                if !coordinator.is_shutdown() {
                    // Channel full or unexpectedly closed — the Resume event was dropped.
                    // Invalidate applied_state and reset retry counters locally so the next
                    // polling tick forces reconciliation, matching Resume handling.
                    coordinator.invalidate_applied_state();
                    coordinator.reset_retry_counters();
                    emit_warn!(
                        System,
                        SYS_NETWORK_COORDINATOR_ERROR,
                        "Coordinator try_notify failed ({err}) — Resume event dropped, applied_state invalidated"
                    );
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;
    use std::time::Duration;

    #[test]
    #[cfg(unix)]
    fn broken_policy_link_is_not_a_first_run() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let link = dir.path().join("settings.json");
        std::os::unix::fs::symlink("missing-policy", &link)?;
        assert!(startup_settings(&link).is_err());
        assert_eq!(fs::read_link(link)?, Path::new("missing-policy"));
        Ok(())
    }

    #[test]
    fn startup_admission_exits_or_retries_without_defaulting_a_broken_policy() -> std::io::Result<()>
    {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("settings.json");
        let damaged = b"{\"private\":\"do-not-display\",";
        fs::write(&path, damaged)?;
        let mut prompts = 0;
        let exit = admit_startup(&path, |message| {
            assert!(message.starts_with("Invalid settings.json"));
            assert!(!message.contains("do-not-display"));
            prompts += 1;
            false
        });
        assert!(exit.is_none());
        assert_eq!(prompts, 1);
        assert_eq!(fs::read(&path)?, damaged);

        let restored = serde_json::to_vec(&Settings {
            protect_during_disconnect: Some(true),
            ..Default::default()
        })?;
        let admitted = admit_startup(&path, |message| {
            prompts += 1;
            match prompts {
                2 => fs::remove_file(&path).unwrap(),
                3 => {
                    assert!(message.starts_with("Missing settings.json"));
                    fs::write(&path, &restored).unwrap();
                }
                _ => panic!("unexpected repair request"),
            }
            true
        });
        assert!(matches!(admitted, Some((policy, settings))
            if policy.authoritative && settings.requires_system_guard()));
        assert_eq!(fs::read(&path)?, restored);
        Ok(())
    }

    #[test]
    fn disconnect_protection_distinguishes_missing_from_explicit_policy() {
        let mut doc = serde_json::to_value(Settings::default()).unwrap();
        assert!(doc.get("protect_during_disconnect").is_none());
        for stored in [None, Some(false), Some(true)] {
            if let Some(value) = stored {
                doc["protect_during_disconnect"] = value.into();
            }
            let policy: Settings = serde_json::from_value(doc.clone()).unwrap();
            assert_eq!(policy.protect_during_disconnect, stored);
            assert_eq!(policy.requires_system_guard(), stored == Some(true));
            assert_eq!(
                policy.check_tun_outbound(),
                stored != Some(false) && cfg!(any(windows, target_os = "macos"))
            );
            let mut enabled = policy.clone();
            enabled.tun_enabled = Some(true);
            assert_eq!(
                enabled.requires_system_guard(),
                stored.unwrap_or(cfg!(any(windows, target_os = "macos", target_os = "linux")))
            );
            assert_eq!(serde_json::to_value(policy).unwrap(), doc);
        }
        doc["protect_during_disconnect"] = serde_json::Value::Null;
        assert!(serde_json::from_value::<Settings>(doc).is_err());
    }

    #[test]
    fn startup_never_resets_unreadable_or_ambiguous_policy() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("settings.json");
        assert!(matches!(startup_settings(&path), Ok(None)));
        let strict = Settings {
            protect_during_disconnect: Some(true),
            ..Default::default()
        };
        let json = serde_json::to_string(&strict)?;
        fs::write(&path, &json)?;
        assert!(matches!(startup_settings(&path), Ok(Some(s)) if s.requires_system_guard()));
        let duplicate = json.replacen('{', r#"{"protect_during_disconnect":false,"#, 1);
        for invalid in [duplicate.as_str(), r#"{"protect_during_disconnect":true,"#] {
            fs::write(&path, invalid)?;
            assert!(startup_settings(&path).is_err());
            assert_eq!(fs::read_to_string(&path)?, invalid);
        }
        assert!(startup_settings(dir.path()).is_err());
        Ok(())
    }

    #[test]
    fn legacy_federation_requires_an_explicit_opt_out() -> Result<(), serde_json::Error> {
        let mut raw = serde_json::to_value(Settings::default())?;
        assert!(serde_json::from_value::<Settings>(raw.clone())?.federation_enabled());
        raw.as_object_mut().unwrap().remove("node_federation");
        assert!(serde_json::from_value::<Settings>(raw.clone())?.federation_enabled());
        raw["node_federation"] = false.into();
        assert!(!serde_json::from_value::<Settings>(raw)?.federation_enabled());
        Ok(())
    }

    #[test]
    fn full_save_keeps_choices_written_since_its_read() {
        let mut current = Settings::default();
        current
            .last_proxy_selection
            .insert("a.yaml".to_owned(), "new".to_owned());
        current
            .primary_group_preference
            .insert("a.yaml".to_owned(), "Main".to_owned());
        let mut next = Settings {
            ui_scale: 1.25,
            ..Settings::default()
        };
        current.kernel.kind = zephyr_kernel::KernelKind::SingBox;
        current.node_federation = Some(false);
        current.protect_during_disconnect = Some(true);
        next.node_federation = Some(true);
        current.last_config = Some("b.yaml".to_owned());
        next.last_proxy_selection
            .insert("a.yaml".to_owned(), "old".to_owned());
        next.last_config = Some("a.yaml".to_owned());
        current.subscription_user_agent = Some("clash-verge/v2".to_owned());
        keep_backend_owned(&mut next, &current);
        assert_eq!(next.kernel, current.kernel);
        assert_eq!(next.node_federation, current.node_federation);
        assert!(next.requires_system_guard());
        assert_eq!(next.last_config.as_deref(), Some("b.yaml"));
        assert_eq!(
            next.subscription_user_agent.as_deref(),
            Some("clash-verge/v2")
        );
        assert_eq!(
            next.last_proxy_selection.get("a.yaml").map(String::as_str),
            Some("new")
        );
        assert_eq!(
            next.primary_group_preference
                .get("a.yaml")
                .map(String::as_str),
            Some("Main")
        );
        assert!((next.ui_scale - 1.25).abs() < f64::EPSILON);
    }

    #[test]
    fn settings_v2_migration_pins_legacy_args_to_mihomo() {
        let directory = tempfile::tempdir().expect("temporary settings directory");
        let path = directory.path().join("settings.json");
        let settings = Settings {
            schema_version: 1,
            custom_args: [
                "-ext-ui",
                " ",
                "-m",
                "--SECRET=x",
                "--log-level",
                "debug",
                "-d",
            ]
            .map(str::to_owned)
            .to_vec(),
            ..Settings::default()
        };
        let migrated = migrate_settings(settings, &path);
        assert_eq!(migrated.schema_version, CURRENT_SCHEMA_VERSION);
        assert_eq!(migrated.kernel, zephyr_kernel::KernelSelection::MIHOMO);
        assert_eq!(
            migrated.kernel_args.get(&zephyr_kernel::KernelKind::Mihomo),
            Some(&vec!["--log-level".to_owned(), "debug".to_owned()])
        );
        assert_eq!(migrated.custom_args, vec!["--log-level", "debug"]);
    }

    #[test]
    fn speed_test_is_off_unless_saved_on() {
        let old: Settings = serde_json::from_str(
            r#"{"close_to_tray":true,"auto_update":false,"autostart":false,"theme":null,"last_config":null}"#,
        )
        .expect("settings from before the switch still load");
        assert!(!old.speed_test_enabled);
        assert!(!Settings::default().speed_test_enabled);
        let on: Settings = serde_json::from_str(
            r#"{"close_to_tray":true,"auto_update":false,"autostart":false,"theme":null,"last_config":null,"speed_test_enabled":true}"#,
        )
        .expect("saved switch loads");
        assert!(on.speed_test_enabled);
        let saved = serde_json::to_value(&on).expect("settings serialize");
        assert_eq!(
            saved.get("speed_test_enabled"),
            Some(&serde_json::Value::Bool(true))
        );
    }

    #[test]
    fn test_rate_limiter_allows_first_call() {
        let limiter = RateLimiter::new();
        assert!(limiter.check_rate_limit("test_cmd", 1000));
    }

    #[test]
    fn test_rate_limiter_blocks_rapid_calls() {
        let limiter = RateLimiter::new();
        assert!(limiter.check_rate_limit("rapid_cmd", 500));
        assert!(!limiter.check_rate_limit("rapid_cmd", 500));
    }

    #[test]
    fn test_rate_limiter_allows_after_interval() {
        let limiter = RateLimiter::new();
        assert!(limiter.check_rate_limit("delayed_cmd", 50));
        assert!(!limiter.check_rate_limit("delayed_cmd", 50));
        thread::sleep(Duration::from_millis(60));
        assert!(limiter.check_rate_limit("delayed_cmd", 50));
    }

    #[test]
    fn test_rate_limiter_different_keys_independent() {
        let limiter = RateLimiter::new();
        assert!(limiter.check_rate_limit("cmd_a", 500));
        assert!(limiter.check_rate_limit("cmd_b", 500));
        assert!(!limiter.check_rate_limit("cmd_a", 500));
        assert!(!limiter.check_rate_limit("cmd_b", 500));
        assert!(limiter.check_rate_limit("cmd_c", 500));
    }

    #[test]
    fn test_webview_health_defaults_and_destroy_notify() {
        let health = WebviewHealth::default();
        assert!(health.last_heartbeat_ms.load(Ordering::Relaxed) >= 1);
        let (reconstructing, lightweight_destroying, pending_show, suppress_auto_show) = {
            let lifecycle = health.lock_lifecycle();
            (
                lifecycle.reconstructing,
                lifecycle.lightweight_destroying,
                lifecycle.pending_show_after_recreate,
                lifecycle.suppress_startup_auto_show,
            )
        };
        assert!(!reconstructing);
        assert!(!lightweight_destroying);
        assert!(!pending_show);
        assert!(!suppress_auto_show);
        #[cfg(target_os = "windows")]
        assert!(!health.show_probe_in_flight.load(Ordering::Relaxed));

        let rt_res = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build();
        assert!(rt_res.is_ok());
        if let Ok(rt) = rt_res {
            rt.block_on(async {
                let notified = health.destroy_notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                health.destroy_notify.notify_waiters();
                let woke = tokio::time::timeout(Duration::from_millis(200), notified)
                    .await
                    .is_ok();
                assert!(woke);
            });
        }
    }

    #[test]
    fn test_window_lifecycle_state_hidden_recovery_coalesces_show_click() {
        let mut state = WindowLifecycleState::default();

        // Hidden crash recovery starts with `show_after = false`: startup auto-show is suppressed.
        assert!(state.try_begin_reconstruct(false, None));
        assert!(state.reconstructing);
        assert!(!state.pending_show_after_recreate);
        assert!(state.suppress_startup_auto_show);

        // Concurrent user tray click coalesces and lifts startup suppression.
        assert!(state.coalesce_show_if_busy());
        assert!(state.pending_show_after_recreate);
        assert!(!state.suppress_startup_auto_show);

        // Another concurrent `try_begin_reconstruct(true, None)` fails cleanly while preserving show intent.
        assert!(!state.try_begin_reconstruct(true, None));
        assert!(state.pending_show_after_recreate);

        // UI thread consumes pending show; a late click before gate release is drained on finish.
        assert!(state.take_pending_show());
        assert!(!state.pending_show_after_recreate);
        assert!(state.coalesce_show_if_busy());
        assert_eq!(
            state.finish_reconstruct(true, false, None),
            ReconstructFinishAction::ShowWindow
        );
        assert!(!state.reconstructing);
        assert!(!state.pending_show_after_recreate);
    }

    #[test]
    fn test_window_lifecycle_state_lightweight_destroy_coalesces_show_click() {
        let mut state = WindowLifecycleState::default();

        state.begin_lightweight_destroy();
        assert!(state.lightweight_destroying);

        // Tray click during lightweight teardown coalesces instead of touching dying window.
        assert!(state.coalesce_show_if_busy());
        assert!(state.pending_show_after_recreate);

        // `WindowEvent::Destroyed` clears flag and signals caller to recreate & show.
        assert_eq!(
            state.on_main_window_destroyed(),
            DestroyOutcome::Recreate { show_after: true }
        );
        assert!(!state.lightweight_destroying);
        assert!(!state.pending_show_after_recreate);

        // Subsequent destroy with no coalesced click runs normal teardown.
        state.begin_lightweight_destroy();
        assert_eq!(
            state.on_main_window_destroyed(),
            DestroyOutcome::NormalTeardown
        );
    }

    #[test]
    fn test_window_lifecycle_state_failed_reconstruct_and_late_destroy_cases() {
        let mut state = WindowLifecycleState::default();

        // 1. Ordinary build failure clears pending show and does NOT retry automatically.
        assert!(state.try_begin_reconstruct(true, None));
        assert!(state.pending_show_after_recreate);
        assert_eq!(
            state.finish_reconstruct(false, false, None),
            ReconstructFinishAction::None
        );
        assert!(!state.reconstructing);
        assert!(!state.pending_show_after_recreate);
        assert_eq!(state.late_destroy_recreate, None);
        assert!(!state.suppress_startup_auto_show);

        // 2. Hidden recovery teardown timeout preserves hidden rebuild intent for late destroy.
        assert!(state.try_begin_reconstruct(false, None));
        assert_eq!(
            state.finish_reconstruct(false, true, None),
            ReconstructFinishAction::None
        );
        assert!(!state.reconstructing);
        assert_eq!(state.late_destroy_recreate, Some(false));
        assert_eq!(
            state.on_main_window_destroyed(),
            DestroyOutcome::Recreate { show_after: false }
        );
        assert_eq!(state.late_destroy_recreate, None);

        // 2b. A Show click after a hidden teardown timeout upgrades late-destroy intent to visible.
        assert!(state.try_begin_reconstruct(false, None));
        assert_eq!(
            state.finish_reconstruct(false, true, None),
            ReconstructFinishAction::None
        );
        assert!(!state.coalesce_show_if_busy());
        assert_eq!(state.late_destroy_recreate, Some(true));
        assert_eq!(
            state.on_main_window_destroyed(),
            DestroyOutcome::Recreate { show_after: true }
        );
    }

    #[test]
    fn test_window_lifecycle_state_late_destroy_inheritance_and_race() {
        let mut state = WindowLifecycleState::default();

        // Timed-out Show recovery inherited by a subsequent hidden recovery preserves Show.
        assert!(state.try_begin_reconstruct(true, None));
        assert_eq!(
            state.finish_reconstruct(false, true, None),
            ReconstructFinishAction::None
        );
        assert_eq!(state.late_destroy_recreate, Some(true));
        assert!(state.try_begin_reconstruct(false, None));
        assert!(state.pending_show_after_recreate);
        assert!(!state.suppress_startup_auto_show);

        // Destroy arriving right before gate release on teardown timeout triggers RecreateNow.
        assert_eq!(
            state.on_main_window_destroyed(),
            DestroyOutcome::HandledByActiveReconstruct
        );
        assert_eq!(
            state.finish_reconstruct(false, true, None),
            ReconstructFinishAction::RecreateNow {
                show_after: true,
                failed_generation: None,
            }
        );
        assert_eq!(state.late_destroy_recreate, None);
    }

    #[test]
    fn test_window_lifecycle_state_replacement_closed_before_gate_release() {
        let mut state = WindowLifecycleState::default();

        // Replacement window built (`recreation_ready = true`), then closed before gate drop:
        // must request post-destroy cleanup (invalidate heartbeat + restore DNS).
        assert!(state.try_begin_reconstruct(true, None));
        assert!(state.take_pending_show());
        assert_eq!(
            state.on_main_window_destroyed(),
            DestroyOutcome::HandledByActiveReconstruct
        );
        assert_eq!(
            state.finish_reconstruct(true, false, None),
            ReconstructFinishAction::CleanupAfterDestroyedReplacement
        );
        assert!(!state.reconstructing);
    }

    #[test]
    fn test_window_lifecycle_state_replacement_crashed_before_gate_release() {
        let mut state = WindowLifecycleState::default();

        // Reconstruction #1 builds replacement gen 2; before gate drops, gen 2 crashes.
        assert!(state.try_begin_reconstruct(false, Some(1)));
        assert!(!state.try_begin_reconstruct(false, Some(2)));
        assert_eq!(
            state.finish_reconstruct(true, false, Some(2)),
            ReconstructFinishAction::RecreateNow {
                show_after: false,
                failed_generation: Some(2),
            }
        );

        // A stale failure for old gen 1 arriving during reconstruction is ignored once gen 2 is active.
        assert!(state.try_begin_reconstruct(false, Some(1)));
        assert!(!state.try_begin_reconstruct(false, Some(1)));
        assert_eq!(
            state.finish_reconstruct(true, false, Some(2)),
            ReconstructFinishAction::None
        );
    }

    #[test]
    fn window_build_timeout_cancels_queued_work() {
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap()
            .block_on(async {
                let (tx, rx) = tokio::sync::oneshot::channel();
                assert!(super::wait_for_ui_build(rx, std::time::Duration::ZERO)
                    .await
                    .unwrap_err()
                    .contains("timed out"));
                assert!(tx.is_closed());
                let (tx, rx) = tokio::sync::oneshot::channel();
                tx.send(Ok(())).unwrap();
                assert!(
                    super::wait_for_ui_build(rx, std::time::Duration::from_secs(1))
                        .await
                        .is_ok()
                );
            });
    }

    #[test]
    fn test_window_lifecycle_state_lightweight_destroy_timeout() {
        let mut state = WindowLifecycleState::default();
        let seq = state.begin_lightweight_destroy();
        assert!(state.coalesce_show_if_busy());
        // Stale sequence token must be ignored.
        assert!(!state.timeout_lightweight_destroy(seq.wrapping_sub(1), false));
        assert!(state.lightweight_destroying);
        // Matching sequence clears flag and promotes coalesced Show to `late_destroy_recreate`.
        assert!(state.timeout_lightweight_destroy(seq, false));
        assert!(!state.lightweight_destroying);
        assert_eq!(state.late_destroy_recreate, Some(true));
        assert_eq!(
            state.on_main_window_destroyed(),
            DestroyOutcome::Recreate { show_after: true }
        );
    }
}
