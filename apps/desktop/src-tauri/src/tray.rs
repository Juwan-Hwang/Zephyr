//! Tray icon and menu management
//!
//! This module handles:
//! - Tray icon display and state changes
//! - Context menu with proxy controls
//! - Left-click to show window, right-click to show menu

use serde::{Deserialize, Serialize};
use std::sync::{Arc, Mutex};
use tauri::{
    image::Image,
    menu::{MenuBuilder, MenuItem, PredefinedMenuItem, SubmenuBuilder},
    tray::TrayIconBuilder,
    AppHandle, Manager as _,
};

use crate::core_manager::core::{CoreData, ProxyEndpoint};
use crate::core_manager::CoreState;
use crate::kernel::commands::{ExpectedRun, Session, TrayFamilies};
use crate::kernel::install::Installations;
use crate::sys_proxy;
use zephyr_kernel::KernelKind;

/// Tray menu state for tracking check states
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TrayMenuState {
    pub sys_proxy_enabled: bool,
    pub tun_enabled: bool,
    pub current_mode: String,
    pub active_config: Option<String>,
    pub active_proxy: Option<String>,
    /// i18n labels for `rebuild_tray_menu_from_state` (lightweight mode)
    #[serde(default)]
    pub labels: TrayLabels,
}

/// Localized labels stored in `TrayMenuState` so the Rust-side
/// `rebuild_tray_menu_from_state` can display the correct language
/// even when the frontend/WebView is not available (lightweight mode).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrayLabels {
    pub show: String,
    pub quit: String,
    pub sys_proxy: String,
    pub tun_mode: String,
    pub rule: String,
    pub global: String,
    pub direct: String,
    pub copy_env: String,
    #[serde(default)]
    pub kernel_switch: String,
}

impl Default for TrayLabels {
    fn default() -> Self {
        Self {
            show: "Show Zephyr".to_owned(),
            quit: "Quit".to_owned(),
            sys_proxy: "System Proxy".to_owned(),
            tun_mode: "TUN Mode".to_owned(),
            rule: "Rule".to_owned(),
            global: "Global".to_owned(),
            direct: "Direct".to_owned(),
            copy_env: "Copy Proxy Env".to_owned(),
            kernel_switch: "Switch without saving".to_owned(),
        }
    }
}

/// Wrapper for tray state to work with Tauri's State
#[derive(Default)]
pub struct TrayState(pub Arc<Mutex<TrayMenuState>>, Mutex<Option<FullMenuTun>>);

#[derive(Clone)]
struct FullMenuTun {
    item: MenuItem<tauri::Wry>,
    label: String,
}

/// Configuration info for subscription list
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConfigInfo {
    pub name: String,
    pub is_active: bool,
}

/// Proxy group info for tray menu
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProxyGroupInfo {
    pub name: String,
    #[serde(rename = "type")]
    pub group_type: String,
    pub now: String,
    pub proxies: Vec<ProxyInfo>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProxyInfo {
    pub name: String,
    #[serde(rename = "alive")]
    pub is_alive: Option<bool>,
}

/// Get current tray state
#[tauri::command]
#[allow(clippy::needless_pass_by_value)]
pub fn get_tray_menu_state(app: AppHandle) -> Result<TrayMenuState, String> {
    let state = app.state::<TrayState>();
    let guard = state
        .0
        .lock()
        .map_err(|e| format!("Failed to lock tray state: {e}"))?;
    Ok(guard.clone())
}

/// Update tray menu state
#[tauri::command]
#[allow(clippy::needless_pass_by_value)]
pub fn set_tray_menu_state(app: AppHandle, new_state: TrayMenuState) -> Result<(), String> {
    let tray_state = app.state::<TrayState>();
    let mut guard = tray_state
        .0
        .lock()
        .map_err(|e| format!("Failed to lock tray state: {e}"))?;
    *guard = new_state;
    drop(guard);
    Ok(())
}

/// The last claimed tray icon update: its generation, together with the
/// mode that claim asked for, in a single lock-protected record so the
/// two are never read or written apart. A refresh reads the proxy status
/// slowly (it can shell out), so it snapshots the generation first and
/// claims the next one — under the same lock, leaving the record
/// untouched when the snapshot is stale — only if no direct writer (a
/// proxy toggle, init) has claimed one in the meantime;
/// otherwise its now-stale icon would land on top of the fresher one.
/// Between two refreshes the start ticket (below) decides instead: the
/// later-started read wins, whichever of them finishes first.
///
/// Claiming alone cannot order the icon writes themselves: `set_icon`
/// runs on the main thread and waits for it, so holding a lock across
/// it could deadlock against a main-thread caller waiting for the same
/// lock, and a writer can still be mid-apply when a newer claim lands.
/// After applying, a writer that finds a newer claim re-applies that
/// claim's mode. The correction is sent after its own stale write, and
/// the newer writer's write lands either before it (the correction
/// repeats the same icon) or after it (it wins directly): either way
/// the last write on the tray is the newest claimed mode. The lock is
/// only ever held for the record update itself, never across `set_icon`.
///
/// The record's third field is the start ticket of the refresh that made
/// the claim (0 when no refresh has claimed yet): refreshes take a ticket
/// from `TRAY_ICON_REFRESH_TICKET` before they start reading, so a claim
/// can tell a later-started refresh's claim (higher ticket — it wins)
/// from a direct writer's claim. The fourth field counts direct claims
/// on its own: a refresh snapshots it before reading and yields when it
/// moved, however the generation got there — detecting a direct claim
/// only from "generation moved, ticket unchanged" misses the case where
/// another refresh claimed first and a direct writer claimed after it,
/// which leaves the ticket changed as well. See `refresh_tray_icon`.
static TRAY_ICON_CLAIM: Mutex<(u64, String, u64, u64)> = Mutex::new((0, String::new(), 0, 0));

/// Hands out the start tickets that order tray icon refreshes by when
/// their status read began (see `TRAY_ICON_CLAIM`).
static TRAY_ICON_REFRESH_TICKET: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

fn lock_tray_icon_claim() -> std::sync::MutexGuard<'static, (u64, String, u64, u64)> {
    TRAY_ICON_CLAIM
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Record `mode` as the newest claim and publish its generation.
fn claim_tray_icon(mode: &str) -> u64 {
    let mut claim = lock_tray_icon_claim();
    claim.0 += 1;
    claim.3 += 1;
    mode.clone_into(&mut claim.1);
    claim.0
}

/// The newest claim: its generation and the mode it asked for.
fn claimed_tray_icon() -> (u64, String) {
    let claim = lock_tray_icon_claim();
    (claim.0, claim.1.clone())
}

/// Pick the idle (no proxy mode active) tray icon for the current platform.
///
/// - macOS: a pure-black template image. The system tints template images
///   to match the menu bar, so it must be applied with
///   `set_icon_templated`.
/// - Windows: a plain glyph on transparency — ink for light taskbars, white
///   for dark ones. The taskbar follows the *system* colour mode
///   (`SystemUsesLightTheme` in the registry), which Windows keeps separate
///   from the *app* colour mode that `window.theme()` reports, so the
///   registry value is the source of truth here.
/// - Other platforms: the full app icon tile, as before.
// Not a `const fn` on Windows, where the body reads the registry at
// runtime; the lint only sees the constant-looking fallback body on
// platforms where the other branches are compiled out.
#[allow(clippy::missing_const_for_fn)]
fn idle_tray_icon(app: &AppHandle) -> (&'static [u8], bool) {
    #[cfg(target_os = "macos")]
    {
        let _ = app;
        (include_bytes!("../icons/tray-idle-template.png"), true)
    }
    #[cfg(target_os = "windows")]
    {
        if windows_taskbar_uses_dark_mode(app) {
            (include_bytes!("../icons/tray-idle-dark.png"), false)
        } else {
            (include_bytes!("../icons/tray-idle-light.png"), false)
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let _ = app;
        #[allow(clippy::large_include_file)]
        let bytes: &[u8] = include_bytes!("../icons/icon.png");
        (bytes, false)
    }
}

/// The taskbar colour mode from the registry, when it can be read:
/// `Some(true)` for a light taskbar, `Some(false)` for a dark one.
#[cfg(target_os = "windows")]
fn system_uses_light_theme() -> Option<bool> {
    winreg::RegKey::predef(winreg::enums::HKEY_CURRENT_USER)
        .open_subkey(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize")
        .and_then(|key| key.get_value::<u32, _>("SystemUsesLightTheme"))
        .ok()
        .map(|value| value == 1)
}

/// Whether the Windows taskbar is in dark mode.
///
/// Reads `SystemUsesLightTheme` from the Personalize key. When the value
/// cannot be read, fall back to the main window's theme (the app colour
/// mode — not always the taskbar's, but the closest available signal),
/// and then to light: consumer editions of Windows 11 ship with a light
/// taskbar by default (only the commercial editions default to dark).
#[cfg(target_os = "windows")]
fn windows_taskbar_uses_dark_mode(app: &AppHandle) -> bool {
    match system_uses_light_theme() {
        Some(light) => !light,
        None => app
            .get_webview_window("main")
            .and_then(|window| window.theme().ok())
            .is_some_and(|theme| theme == tauri::Theme::Dark),
    }
}

/// Apply the tray icon for `mode`: "tun", "sysproxy", or idle for anything else.
pub fn apply_tray_icon(app: &AppHandle, mode: &str) -> Result<(), String> {
    // Claim the newest generation: any refresh still holding an older
    // snapshot will now skip applying its stale result.
    let generation = claim_tray_icon(mode);
    apply_tray_icon_reconciled(app, generation, mode)
}

/// Apply the icon for a claim, then keep re-applying the newest claimed
/// mode for as long as newer claims landed while an apply was in flight,
/// so a stale write never stays on the tray (see `TRAY_ICON_CLAIM`).
fn apply_tray_icon_reconciled(
    app: &AppHandle,
    mut generation: u64,
    initial_mode: &str,
) -> Result<(), String> {
    let mut mode = initial_mode.to_owned();
    loop {
        let result = apply_tray_icon_now(app, &mode);
        let (latest_generation, latest_mode) = claimed_tray_icon();
        if latest_generation == generation {
            return result;
        }
        generation = latest_generation;
        mode = latest_mode;
    }
}

fn apply_tray_icon_now(app: &AppHandle, mode: &str) -> Result<(), String> {
    let tray = app
        .tray_by_id("main")
        .ok_or_else(|| "Tray icon not found".to_owned())?;

    #[allow(clippy::large_include_file)]
    let (icon_bytes, as_template): (&[u8], bool) = match mode {
        "tun" => (include_bytes!("../icons/tray-tun.png"), false),
        "sysproxy" => (include_bytes!("../icons/tray-proxy.png"), false),
        _ => idle_tray_icon(app),
    };

    let image = Image::from_bytes(icon_bytes).map_err(|e| format!("Failed to load icon: {e}"))?;

    // Template images only exist on macOS: `set_icon_templated` sets the
    // icon and its template flag in one call, and plain `set_icon` clears
    // the flag, so the coloured state icons are never tinted monochrome.
    // Elsewhere `set_icon_templated` is the same as `set_icon`.
    if as_template {
        tray.set_icon_templated(Some(image))
    } else {
        tray.set_icon(Some(image))
    }
    .map_err(|e| format!("Failed to set icon: {e}"))
}

/// Re-read the proxy status and re-apply the tray icon for it, unless a
/// newer icon update landed while the status was being read. Callers run
/// this off the window event thread (see the theme handler in lib.rs):
/// the status lookup can shell out, but that gap must not let this
/// refresh overwrite a fresher icon with the mode it read earlier.
pub fn refresh_tray_icon(app: &AppHandle) {
    // Take a start ticket before reading the status: refreshes are ordered
    // by when their read *started*, not by when it finished. Two refreshes
    // can snapshot the same claim generation (the claim only moves when a
    // read finishes), so the generation check alone lets the first to
    // finish win — and a slow read that started before the core started
    // would claim its stale result over a fresher read that started after
    // it but finished later, leaving the idle icon on a running core.
    let (ticket, snapshot_direct) = take_refresh_ticket();
    // A failed status read says nothing about the current mode: claiming
    // the idle mode for it would paint over a TUN or system-proxy icon
    // that is actually on. Keep the icon already showing instead; the
    // next successful refresh corrects it if it was stale.
    let mode = match get_tray_proxy_status_blocking(app.clone()) {
        Ok(mode) => mode,
        Err(error) if error == TUN_UNCONFIRMED => "default".to_owned(),
        Err(_) => return,
    };
    claim_refresh_result(app, ticket, snapshot_direct, &mode);
}

/// Take the start ticket and direct-claim snapshot a status read is
/// ordered by (see `refresh_tray_icon` and `TRAY_ICON_CLAIM`).
fn take_refresh_ticket() -> (u64, u64) {
    let ticket = TRAY_ICON_REFRESH_TICKET.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
    let snapshot_direct = {
        let claim = lock_tray_icon_claim();
        claim.3
    };
    (ticket, snapshot_direct)
}

/// Claim `mode` for a status read that took `ticket` and snapshotted the
/// direct-claim sequence at `snapshot_direct`, then apply it.
/// Claim the next generation under the same lock that records the mode.
/// Yield to a refresh that started later and already claimed (its ticket
/// outranks this one), and to any direct claim (a proxy toggle, init)
/// that landed while this read was running — the direct
/// sequence counts those on their own, so a direct claim is detected
/// even when another refresh claimed in between and moved the ticket
/// as well. An earlier-started refresh claiming in the meantime
/// (ticket changed, but below this one, direct sequence untouched)
/// does not block this fresher read: it claims over that result, and
/// the earlier refresh's own correction pass re-applies the newest
/// claim after its write.
fn claim_refresh_result(app: &AppHandle, ticket: u64, snapshot_direct: u64, mode: &str) {
    let generation = {
        let mut claim = lock_tray_icon_claim();
        if claim.2 > ticket {
            return;
        }
        if claim.3 != snapshot_direct {
            return;
        }
        claim.0 += 1;
        mode.clone_into(&mut claim.1);
        claim.2 = ticket;
        claim.0
    };
    let _ = apply_tray_icon_reconciled(app, generation, mode);
}

/// Watch the Windows taskbar colour mode for the app's whole lifetime.
///
/// The window-event handlers in `lib.rs` cannot cover a taskbar-only
/// change while the main window is hidden to the tray or destroyed in
/// lightweight mode — exactly when the tray icon is the only visible
/// surface — because both handlers need an event from that window. This
/// watcher is app-level instead: it polls the registry value (a cheap
/// local read) and refreshes the icon when the value flips. The refresh
/// goes through the same generation claim as every other icon update,
/// so it never overwrites a fresher mode.
#[cfg(target_os = "windows")]
pub fn watch_windows_taskbar_theme(app: AppHandle) {
    std::thread::spawn(move || {
        let mut last = system_uses_light_theme();
        loop {
            std::thread::sleep(std::time::Duration::from_secs(2));
            let current = system_uses_light_theme();
            if current.is_some() && current != last {
                last = current;
                refresh_tray_icon(&app);
            }
        }
    });
}

/// Change tray icon based on mode
#[tauri::command]
pub async fn change_tray_icon(app: AppHandle, mode: String) -> Result<(), String> {
    // The status read below can shell out to the system proxy tools, so
    // it runs on a blocking task: as a synchronous command it would run
    // on the main thread and stall the UI for the whole lookup.
    tauri::async_runtime::spawn_blocking(move || change_tray_icon_blocking(&app, &mode))
        .await
        .map_err(|e| format!("Tray icon task failed: {e}"))
}

/// The blocking half of `change_tray_icon`.
fn change_tray_icon_blocking(app: &AppHandle, sent_mode: &str) {
    // The mode the frontend sends was derived from a status read that a
    // core start or stop can already have overtaken: a backend refresh
    // may have painted the current icon while that read was in flight,
    // and the frontend's own sequence check only orders frontend calls
    // against each other. When the backend can read the status itself,
    // its fresher read is the mode to claim; the sent mode only stands
    // when that read fails, which is also the case the frontend derived
    // it from its store as a fallback for.
    //
    // That read goes through the same ticket and claim protocol as a
    // backend refresh instead of claiming its result directly: the read
    // itself can wait on the system proxy lookup, and a core stop that
    // lands in that gap refreshes the icon to idle — an unconditional
    // claim afterwards would put the stale mode back on top, with no
    // frontend sync in lightweight mode to repair it. Yielding to the
    // stop's later-started refresh keeps the icon it painted.
    let (ticket, snapshot_direct) = take_refresh_ticket();
    let fresh = get_tray_proxy_status_blocking(app.clone());
    let icon_mode = match fresh.as_deref() {
        Ok("tun") => "tun",
        Ok("sysproxy") => "sysproxy",
        Ok(_) => "default",
        Err(error) if error == TUN_UNCONFIRMED => "default",
        Err(_) => sent_mode,
    };
    claim_refresh_result(app, ticket, snapshot_direct, icon_mode);
}

/// The mode of the icon the tray is actually showing, from the newest
/// claim every icon writer records (see `TRAY_ICON_CLAIM`).
///
/// The frontend's periodic sync compares this against the mode the
/// backend's live status implies: comparing two derivations of that
/// status instead would agree with each other even when the icon on
/// the tray is a different one — a stopped core's leftover TUN icon,
/// or an idle icon painted while the core was mid-restart — and the
/// mismatch would never be corrected. Claims recorded for a running
/// or stopped core ("running" / "stopped") both applied the idle icon,
/// like every mode other than the two active ones.
#[tauri::command]
#[must_use]
pub fn get_tray_icon_mode() -> String {
    match claimed_tray_icon().1.as_str() {
        "tun" => "tun".to_owned(),
        "sysproxy" => "sysproxy".to_owned(),
        _ => "default".to_owned(),
    }
}

/// Get current proxy mode for tray status
#[tauri::command]
pub async fn get_tray_proxy_status(app: AppHandle) -> Result<String, String> {
    // The status read can shell out to the system proxy tools, so it
    // runs on a blocking task: as a synchronous command it would run
    // on the main thread and stall the UI for the whole lookup — the
    // same treatment `change_tray_icon` already gets. The frontend's
    // periodic sync invokes this on every tick (and the TUN alignment
    // re-reads it), so the stall would repeat all session long.
    tauri::async_runtime::spawn_blocking(move || get_tray_proxy_status_blocking(app))
        .await
        .map_err(|e| format!("Tray status task failed: {e}"))?
}

/// The blocking half of `get_tray_proxy_status`, for the backend's own
/// status readers, which already run off the main thread.
#[allow(clippy::needless_pass_by_value)]
pub fn get_tray_proxy_status_blocking(app: AppHandle) -> Result<String, String> {
    let tun = TrayTun::capture(&app);
    if matches!(tun, TrayTun::Stopped) {
        return Ok("stopped".to_owned());
    }
    if tun.shown(&app).ok_or(TUN_UNCONFIRMED)? {
        return Ok("tun".to_owned());
    }

    // Propagate a failed system-proxy read instead of reporting it as
    // off: callers already fall back on `Err` (the frontend-sent mode in
    // `change_tray_icon_blocking`, keeping the current icon in
    // `refresh_tray_icon`), and swallowing the error here would paint
    // the idle icon over a proxy that is actually on.
    let sys_proxy_enabled = sys_proxy::get_sys_proxy()?;

    if sys_proxy_enabled {
        Ok("sysproxy".to_owned())
    } else {
        Ok("running".to_owned())
    }
}

const TUN_UNCONFIRMED: &str = "TUN_UPDATE_UNCONFIRMED: no current TUN readback";

/// A missing PATCH and a PATCH with no readback have different meanings.
/// A checked wake delivery can differ from the saved preference.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TrayTun {
    Stopped,
    Running,
    Delivered(bool),
    Patched(Option<bool>),
}

impl TrayTun {
    fn capture(app: &AppHandle) -> Self {
        let state = app.state::<CoreState>();
        let core = crate::backend_event::lock_best_effort(&state.0);
        let running = crate::core_manager::core::subscription::core_running_from(
            core.started_at().is_some(),
            core.process().is_some(),
            core.last_port().is_some(),
        );
        let snapshot = Self::snapshot(&core, running);
        drop(core);
        snapshot
    }

    pub(crate) fn snapshot(core: &CoreData, running: bool) -> Self {
        if !running {
            return Self::Stopped;
        }
        if core.runtime_reload_unconfirmed() {
            return Self::Patched(None);
        }
        if let Some(config) = core.applied() {
            if let Some(patch) = config.tun_patch {
                return Self::Patched(patch.enabled);
            }
            if let Some(tun) = config.text.wake_tun {
                return Self::Delivered(tun);
            }
        }
        // A service device was checked independently of the desktop token.
        // Never let ordinary launch suppression mask a running tunnel.
        if let zephyr_kernel::control::Fact::Observed(tun) = core.runtime_facts().tun_enabled {
            return Self::Delivered(tun);
        }
        Self::Running
    }

    fn shown(self, app: &AppHandle) -> Option<bool> {
        self.resolve(
            crate::core_manager::core::tun_manager::live_tun_override,
            || {
                applicable_tun_preference(app)
                    .unwrap_or_else(|| get_tun_status_from_config(app).unwrap_or(false))
            },
        )
    }

    pub(crate) fn resolve(
        self,
        live: impl FnOnce() -> Option<bool>,
        saved: impl FnOnce() -> bool,
    ) -> Option<bool> {
        match self {
            Self::Patched(value) => value,
            Self::Delivered(value) => Some(value),
            Self::Running => Some(live().unwrap_or_else(saved)),
            Self::Stopped => Some(saved()),
        }
    }
}

/// The saved TUN preference as far as this process can apply it.
///
/// Windows: an unelevated process starts the core without TUN whatever
/// the preference says (see `Settings::to_global_prefs`), so it reports
/// TUN off without a confirmed service device. A saved preference alone
/// never authorizes starting the service.
fn applicable_tun_preference(app: &AppHandle) -> Option<bool> {
    #[cfg(target_os = "windows")]
    if !crate::elevation::is_elevated() {
        return Some(false);
    }
    let settings_state = app.state::<crate::SettingsState>();
    let guard = settings_state
        .0
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    guard.tun_enabled
}

fn tray_tun_shown_enabled(app: &AppHandle) -> Option<bool> {
    TrayTun::capture(app).shown(app)
}

fn tun_item_state(text: &str, enabled: Option<bool>) -> (String, bool) {
    let indicator = match enabled {
        Some(true) => "●",
        Some(false) => "○",
        None => "?",
    };
    (format!("{indicator} {text}"), enabled.is_some())
}

// A delayed confirmation can leave the store's value unchanged, in which
// case the webview never sends another full menu. Read at repaint time.
fn repaint_full_menu_tun(app: &AppHandle) {
    let state = app.state::<TrayState>();
    let installed = crate::backend_event::lock_best_effort(&state.1).clone();
    if let Some(current) = installed {
        let (label, enabled) = tun_item_state(&current.label, tray_tun_shown_enabled(app));
        let _ = current.item.set_text(label);
        let _ = current.item.set_enabled(enabled);
    }
}

/// Get TUN status from config file
/// `run_config.yaml` is what Mihomo loaded at core start, so it only
/// reflects the state as of that start
fn get_tun_status_from_config(app: &AppHandle) -> Result<bool, String> {
    let paths = crate::core_manager::ensure_app_storage(app)?;
    let run_config_path = paths.core_dir.join("run_config.yaml");

    if !run_config_path.exists() {
        return Ok(false);
    }

    let content = std::fs::read_to_string(&run_config_path)
        .map_err(|e| format!("Failed to read run_config.yaml: {e}"))?;

    let yaml: serde_yaml::Value =
        serde_yaml::from_str(&content).map_err(|e| format!("Failed to parse YAML: {e}"))?;

    // Check tun.enable in config
    Ok(yaml
        .get("tun")
        .and_then(|tun| tun.get("enable"))
        .and_then(serde_yaml::Value::as_bool)
        .unwrap_or(false))
}

/// Initialize tray with left-click to show window, right-click for menu
pub fn init_tray(app: &AppHandle) -> Result<(), String> {
    // Build initial simple menu using MenuBuilder
    let show_i = MenuItem::with_id(app, "show", "Show", true, None::<&str>)
        .map_err(|e| format!("Failed to create show menu item: {e}"))?;

    let quit_i = MenuItem::with_id(app, "quit", "Quit", true, None::<&str>)
        .map_err(|e| format!("Failed to create quit menu item: {e}"))?;

    let sep = PredefinedMenuItem::separator(app)
        .map_err(|e| format!("Failed to create separator: {e}"))?;

    let menu = MenuBuilder::new(app)
        .item(&show_i)
        .item(&sep)
        .item(&quit_i)
        .build()
        .map_err(|e| format!("Failed to create menu: {e}"))?;

    let mut tray_builder = TrayIconBuilder::with_id("main")
        .menu(&menu)
        .show_menu_on_left_click(false) // Don't show menu on left click
        .on_menu_event(|app, event| {
            handle_menu_event(app, event.id.as_ref());
        })
        .on_tray_icon_event(|tray, event| {
            if let tauri::tray::TrayIconEvent::Click { button, .. } = event {
                if button == tauri::tray::MouseButton::Left {
                    // Left click: show or recreate main window
                    let app = tray.app_handle();
                    show_or_recreate_window(app);
                }
            }
        });

    if let Some(default_icon) = app.default_window_icon() {
        tray_builder = tray_builder.icon(default_icon.clone());
    }

    tray_builder
        .build(app)
        .map_err(|e| format!("Failed to build tray: {e}"))?;

    // Start from the platform's idle icon (template image on macOS,
    // theme-matched glyph on Windows) instead of the window icon.
    let _ = apply_tray_icon(app, "default");

    Ok(())
}

/// Show the main window, or recreate it if it was destroyed (lightweight mode)
/// or if the webview is dead (detected via stale heartbeat).
fn show_or_recreate_window(app: &AppHandle) {
    crate::show_or_recreate_main_window(app);
}

/// Resolve the shell format, falling back to a platform-appropriate default when empty.
///
/// - Empty string → `"powershell"` on Windows, `"bash"` elsewhere.
/// - Non-empty string → returned as-is (caller normalizes case via `format_proxy_env`).
#[must_use]
pub(crate) const fn resolve_proxy_format(format: &str) -> &str {
    if format.is_empty() {
        if cfg!(target_os = "windows") {
            "powershell"
        } else {
            "bash"
        }
    } else {
        format
    }
}

/// Format proxy environment variables for the given shell format and port.
///
/// Linux/macOS shells export both lowercase and uppercase proxy variables
/// for maximum CLI tool compatibility (curl/wget read lowercase, Go reads uppercase).
/// cmd is Windows-only (case-insensitive, single set).
/// PowerShell/NuShell are cross-platform; on macOS/Linux env vars are case-sensitive,
/// so both lowercase and uppercase are set for compatibility.
#[must_use]
pub(crate) fn format_proxy_env(format: &str, endpoint: ProxyEndpoint) -> String {
    // Use the scheme the listener actually speaks. A configuration exposing only
    // `socks-port` has no HTTP listener, so emitting `http://` variables here
    // would hand the user a proxy setting that cannot connect.
    let proxy = endpoint.proxy_url();
    match format.to_ascii_lowercase().as_str() {
        "fish" => format!(
            "set -x http_proxy {proxy}; set -x https_proxy {proxy}; set -x all_proxy {proxy}; set -x HTTP_PROXY {proxy}; set -x HTTPS_PROXY {proxy}; set -x ALL_PROXY {proxy}"
        ),
        "cmd" => format!(
            "set http_proxy={proxy}&set https_proxy={proxy}&set all_proxy={proxy}"
        ),
        "powershell" => format!(
            "$env:http_proxy=\"{proxy}\"; $env:https_proxy=\"{proxy}\"; $env:all_proxy=\"{proxy}\"; $env:HTTP_PROXY=\"{proxy}\"; $env:HTTPS_PROXY=\"{proxy}\"; $env:ALL_PROXY=\"{proxy}\""
        ),
        "nushell" => format!(
            "$env.http_proxy = \"{proxy}\"; $env.https_proxy = \"{proxy}\"; $env.all_proxy = \"{proxy}\"; $env.HTTP_PROXY = \"{proxy}\"; $env.HTTPS_PROXY = \"{proxy}\"; $env.ALL_PROXY = \"{proxy}\""
        ),
        _ => format!(
            "export http_proxy={proxy} https_proxy={proxy} all_proxy={proxy} HTTP_PROXY={proxy} HTTPS_PROXY={proxy} ALL_PROXY={proxy}"
        ),
    }
}

/// Copy proxy environment variables to clipboard.
/// Used by the tray "Copy Proxy Env" menu item.
/// Handles clipboard write directly in Rust — on Linux, `WebKit2GTK`
/// requires window focus for navigator.clipboard, which isn't guaranteed
/// when clicking from the tray menu.
fn copy_proxy_env_to_clipboard(app: &AppHandle) -> Result<(), String> {
    // Get copy_env_format from settings
    let settings_state = app.state::<crate::SettingsState>();
    let format = settings_state
        .0
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .copy_env_format
        .clone();

    // Get the managed proxy endpoint (port *and* scheme) from core state
    let core_state = app.state::<CoreState>();
    let endpoint = core_state
        .0
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .last_proxy_endpoint()
        .ok_or_else(|| "No managed proxy endpoint is configured; nothing to copy".to_owned())?;

    // Resolve format: fall back to platform-appropriate default if empty
    let resolved_format = resolve_proxy_format(&format);
    let text = format_proxy_env(resolved_format, endpoint);

    // Write to clipboard using arboard (cross-platform)
    let mut cb = arboard::Clipboard::new().map_err(|e| format!("Clipboard access failed: {e}"))?;
    cb.set_text(text)
        .map_err(|e| format!("Clipboard write failed: {e}"))?;

    // Emit to frontend for notification (optional — ignored if no WebView)
    crate::backend_event::emit_to_main(app, "tray-copy-env-done", ());
    Ok(())
}

/// Handle tray menu events
fn handle_menu_event(app: &AppHandle, id: &str) {
    match id {
        "show" => {
            show_or_recreate_window(app);
        }
        id if id.starts_with("kernel_preview_") => {
            if let Some(kind) = kernel_preview_kind(id) {
                show_or_recreate_window(app);
                crate::deep_link::deliver(
                    app,
                    crate::deep_link::DeepLinkPayload::KernelSwitch { kind },
                );
            }
        }
        "quit" => {
            // Signal that this is an explicit exit, so ExitRequested won't block it
            if let Some(flag) = app.try_state::<crate::ExplicitExitFlag>() {
                flag.0.store(true, std::sync::atomic::Ordering::SeqCst);
            }
            if let Some(coordinator) =
                app.try_state::<crate::network_coordinator::NetworkCoordinatorHandle>()
            {
                coordinator.shutdown();
            }
            let state = app.state::<CoreState>();
            let _user_stop = crate::core_manager::core::core_process::note_user_stop();
            let _ = crate::core_manager::stop_core_inner(app, &state);
            if let Err(e) = sys_proxy::clear_sys_proxy(app) {
                emit_warn!(
                    System,
                    SYS_PROXY_FAILED,
                    "Failed to clear system proxy on exit: {e}"
                );
            }
            app.cleanup_before_exit();
            app.exit(0);
        }
        "toggle_sysproxy" => {
            toggle_sys_proxy(app);
        }
        "toggle_tun" => {
            toggle_tun(app);
        }
        "mode_rule" | "mode_global" | "mode_direct" => {
            let mode = id.strip_prefix("mode_").unwrap_or("rule");
            crate::backend_event::emit_to_main(app, "tray-mode-changed", mode);
        }
        "copy_env" => {
            let app_handle = app.clone();
            tauri::async_runtime::spawn_blocking(move || {
                if copy_proxy_env_to_clipboard(&app_handle).is_err() {
                    eprintln!("[tray] Failed to copy proxy environment");
                    crate::backend_event::emit_to_main(&app_handle, "tray-copy-env-failed", ());
                }
            });
        }
        _ => {
            // Handle subscription switching (prefix: sub_)
            if let Some(sub_name) = id.strip_prefix("sub_") {
                crate::backend_event::emit_to_main(app, "tray-subscription-changed", sub_name);
            }
            // Handle proxy switching (prefix: proxy_)
            else if let Some(proxy_name) = id.strip_prefix("proxy_") {
                let parts: Vec<&str> = proxy_name.splitn(2, ':').collect();
                if parts.len() == 2 {
                    if let (Some(group), Some(proxy)) = (parts.first(), parts.get(1)) {
                        crate::backend_event::emit_to_main(
                            app,
                            "tray-proxy-changed",
                            serde_json::json!({
                                "group": group,
                                "proxy": proxy
                            }),
                        );
                    }
                }
            }
        }
    }
}

fn toggle_sys_proxy(app: &AppHandle) {
    let current = sys_proxy::get_sys_proxy().unwrap_or(false);
    let new_state = !current;

    let result = if current {
        sys_proxy::disable_sysproxy(app.clone())
    } else {
        // Get the managed proxy endpoint (port *and* scheme) from core state
        // (not the API port)
        let state = app.state::<CoreState>();
        let (endpoint, has_profile, running) = {
            let lock = state
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (
                lock.last_proxy_endpoint(),
                lock.last_config_path().is_some(),
                lock.started_at().is_some(),
            )
        };
        if !running {
            // The profile path is also empty before the core has ever started: say
            // what is actually wrong instead of asking for a subscription.
            emit_error!(
                System,
                SYS_PROXY_TOGGLE_FAILED,
                "System proxy not enabled: the core is not running"
            );
            rebuild_tray_menu_from_state_if_lightweight(app);
            return;
        }
        if !has_profile {
            // The core runs the built-in direct-only config: there is no subscription to
            // route through. Refuse here too, since in close-to-tray mode no WebView is
            // around to undo the switch.
            emit_error!(
                System,
                SYS_PROXY_TOGGLE_FAILED,
                "System proxy not enabled: add a subscription first"
            );
            rebuild_tray_menu_from_state_if_lightweight(app);
            return;
        }
        let Some(proxy_endpoint) = endpoint else {
            // No managed proxy endpoint: enabling the OS proxy would point it at
            // an unmanaged default port with nothing listening.
            //
            // `error`, not `warn`: the frontend only surfaces `error`/`fatal`
            // events as a toast, so a warning leaves the user clicking a menu
            // item that silently refuses and does nothing.
            emit_error!(
                System,
                SYS_PROXY_TOGGLE_FAILED,
                "System proxy not enabled: no managed proxy endpoint is configured"
            );
            rebuild_tray_menu_from_state_if_lightweight(app);
            return;
        };
        // `enable_sysproxy` takes a bare `host:port` and applies it to the HTTP,
        // HTTPS *and* SOCKS settings alike (networksetup on macOS, gsettings on
        // Linux). A SOCKS-only endpoint has no HTTP listener, so enabling it here
        // would advertise it as the system HTTP proxy and break every HTTP
        // request made outside the app.
        //
        // Configuring only the SOCKS settings instead is not an option: most
        // browsers on these platforms ignore the system SOCKS setting, so that
        // would leave the user believing the system proxy is on while their HTTP
        // traffic still goes direct. An explicit refusal is honest.
        if !proxy_endpoint.scheme.serves_http() {
            emit_error!(
                System,
                SYS_PROXY_TOGGLE_FAILED,
                "System proxy not enabled: the managed core exposes only a SOCKS listener. \
                 Enable a mixed or HTTP port in the profile to use the system proxy."
            );
            rebuild_tray_menu_from_state_if_lightweight(app);
            return;
        }
        // The saved bypass list, so a tray toggle applies the same list the
        // settings dialog does (Windows would otherwise reset ProxyOverride
        // to the built-in default).
        let bypass = {
            let settings_state = app.state::<crate::SettingsState>();
            let guard = settings_state
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            sys_proxy::bypass_from_settings(&guard.sys_proxy_bypass, guard.sys_proxy_bypass_local)
        };
        sys_proxy::enable_sysproxy(app.clone(), proxy_endpoint.host_port(), Some(bypass))
    };

    if let Err(e) = result {
        emit_error!(
            System,
            SYS_PROXY_TOGGLE_FAILED,
            "Failed to toggle system proxy: {e}"
        );
        // Operation failed — do not update state, rebuild menu with current state
        rebuild_tray_menu_from_state_if_lightweight(app);
        return;
    }

    // Operation succeeded — update tray state, icon, and menu
    let tray_state = app.state::<TrayState>();
    let mut guard = tray_state
        .0
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    guard.sys_proxy_enabled = new_state;
    drop(guard);
    // Repaint the icon from a fresh status read instead of claiming a
    // mode derived here: the TUN state can change between this toggle's
    // own read and the claim (a hot reload confirming TUN refreshes the
    // icon in between), and an unconditional claim would put the stale
    // system-proxy icon back on top, with no frontend sync in
    // lightweight mode to correct it. `refresh_tray_icon` re-reads the
    // status — which gates TUN on the core actually running, so the
    // disable path for a stopped core still lands on the idle icon —
    // and only claims when no fresher writer landed in the meantime.
    // The refresh re-reads the system-proxy status, which can shell out,
    // and this handler runs on the tray menu thread, so it goes to a
    // blocking task like the theme-change refresh in lib.rs instead of
    // stalling the menu.
    let app_icon = app.clone();
    // `drop` on the handle, not `let _ =`: the handle is a future, and
    // discarding it still lets the blocking task run to completion.
    drop(tauri::async_runtime::spawn_blocking(move || {
        refresh_tray_icon(&app_icon);
    }));

    rebuild_tray_menu_from_state_if_lightweight(app);

    // Also emit to frontend (will be ignored if no WebView, which is fine)
    crate::backend_event::emit_to_main(app, "tray-sysproxy-changed", new_state);
}

fn toggle_tun(app: &AppHandle) {
    // The Windows handoff uses the same renderer guard and single-use
    // admission ticket as the main switch. A legacy PATCH lock would
    // disqualify its own request at desktop admission.
    if !cfg!(windows) && !crate::core_manager::try_acquire_tun_toggle() {
        // TUN is already being toggled, ignore duplicate click
        return;
    }

    // Decide the direction from the state the tray item displays (see
    // `tray_tun_shown_enabled`), not the frontend-fed menu state: an
    // override hot-reload can have flipped TUN on the running core
    // without the menu state ever hearing of it, and toggling from that
    // stale value would emit the state the core is already in — a
    // no-op the user has to click twice to escape.
    let Some(current) = tray_tun_shown_enabled(app) else {
        crate::core_manager::release_tun_toggle();
        return;
    };

    // The toggle runs in the frontend, which also releases the lock. With no
    // main webview (lightweight mode destroyed it), or one whose page has
    // stopped answering (stale heartbeat), nothing would hear the event and
    // the lock would stay taken, blocking every later TUN toggle: release it
    // and open (or recreate) the window instead, where TUN can be switched.
    if app.get_webview_window("main").is_none() || !crate::is_webview_alive(app) {
        crate::core_manager::release_tun_toggle();
        show_or_recreate_window(app);
        return;
    }

    // The frontend releases the legacy lock where applicable.
    crate::backend_event::emit_to_main(app, "tray-tun-changed", !current);
}

fn kernel_preview_kind(id: &str) -> Option<KernelKind> {
    let family = id.strip_prefix("kernel_preview_")?;
    KernelKind::ALL.into_iter().find(|kind| kind.id() == family)
}

fn tray_families(app: &AppHandle) -> Option<TrayFamilies> {
    let state = app.try_state::<CoreState>()?;
    let core = state.0.lock().ok()?;
    Session::tray_families(&core)
}

pub(crate) fn kernel_choices<'a>(
    families: &'a TrayFamilies,
    installed: &'a Installations,
) -> impl Iterator<Item = KernelKind> + 'a {
    std::iter::once(families.active).chain(
        families
            .targets
            .iter()
            .copied()
            .filter(|kind| *kind != families.active && installed.known_installed(*kind)),
    )
}

fn kernel_submenu(
    app: &AppHandle,
    scope: &str,
    snapshot: Option<&TrayFamilies>,
) -> Option<tauri::menu::Submenu<tauri::Wry>> {
    let families = snapshot?;
    let active = families.active;
    let installed = app.try_state::<Installations>()?;
    let mut menu = SubmenuBuilder::new(app, format!("{scope} · {}", active.id()));
    for kind in kernel_choices(families, &installed) {
        let item = MenuItem::with_id(
            app,
            format!("kernel_preview_{}", kind.id()),
            kind.id(),
            kind != active,
            None::<&str>,
        )
        .ok()?;
        menu = menu.item(&item);
    }
    menu.build().ok()
}

/// Both the webview and lightweight refresh must discard the old controller's
/// actions, even when no new controller data can be read.
fn install_session_menu(app: &AppHandle, families: &TrayFamilies) -> Result<(), String> {
    let state = app.state::<TrayState>();
    let labels = crate::backend_event::lock_best_effort(&state.0)
        .labels
        .clone();
    let tray = app.tray_by_id("main").ok_or("Tray icon not found")?;
    let show = MenuItem::with_id(app, "show", &labels.show, true, None::<&str>)
        .map_err(|e| e.to_string())?;
    let quit = MenuItem::with_id(app, "quit", &labels.quit, true, None::<&str>)
        .map_err(|e| e.to_string())?;
    let mut builder = MenuBuilder::new(app).item(&show);
    if let Some(menu) = kernel_submenu(app, &labels.kernel_switch, Some(families)) {
        builder = builder.item(&menu);
    }
    let menu = builder
        .separator()
        .item(&quit)
        .build()
        .map_err(|e| e.to_string())?;
    tray.set_menu(Some(menu)).map_err(|e| e.to_string())?;
    let previous = crate::backend_event::lock_best_effort(&state.1).take();
    drop(previous);
    Ok(())
}

/// Parameters for [`update_tray_full_menu`].
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrayMenuParams {
    expected_run: Option<ExpectedRun>,
    pub show_text: String,
    pub quit_text: String,
    pub sys_proxy_text: String,
    pub tun_text: String,
    pub rule_text: String,
    pub global_text: String,
    pub direct_text: String,
    pub subscriptions_text: String,
    pub proxies_text: String,
    pub copy_env_text: String,
    pub kernel_switch_text: String,
    pub sys_proxy_enabled: bool,
    pub tun_enabled: bool,
    pub configs: Vec<ConfigInfo>,
    pub proxy_groups: Vec<ProxyGroupInfo>,
    pub current_mode: String,
}

/// Update tray menu with new configuration
#[tauri::command]
#[allow(clippy::needless_pass_by_value)]
pub fn update_tray_full_menu(app: AppHandle, params: TrayMenuParams) -> Result<(), String> {
    let families = tray_families(&app);
    if let Some(session) = &families {
        if session.has_controller
            && !params
                .expected_run
                .as_ref()
                .is_some_and(|r| r.matches(session.run))
        {
            return Ok(());
        }
    } else if params.expected_run.is_some() {
        return Ok(());
    }
    let tray = app
        .tray_by_id("main")
        .ok_or_else(|| "Tray icon not found".to_owned())?;

    // Update internal state
    let state = app.state::<TrayState>();
    let mut guard = state
        .0
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    guard.sys_proxy_enabled = params.sys_proxy_enabled;
    guard.tun_enabled = params.tun_enabled;
    guard.current_mode.clone_from(&params.current_mode);
    // Store i18n labels for rebuild_tray_menu_from_state (lightweight mode)
    guard.labels = TrayLabels {
        show: params.show_text.clone(),
        quit: params.quit_text.clone(),
        sys_proxy: params.sys_proxy_text.clone(),
        tun_mode: params.tun_text.clone(),
        rule: params.rule_text.clone(),
        global: params.global_text.clone(),
        direct: params.direct_text.clone(),
        copy_env: params.copy_env_text.clone(),
        kernel_switch: params.kernel_switch_text.clone(),
    };
    drop(guard);

    if let Some(session) = families.as_ref().filter(|f| !f.has_controller) {
        return install_session_menu(&app, session);
    }

    // Build menu items
    let show_i = MenuItem::with_id(&app, "show", &params.show_text, true, None::<&str>)
        .map_err(|e| format!("Failed to create show item: {e}"))?;

    let sep1 = PredefinedMenuItem::separator(&app)
        .map_err(|e| format!("Failed to create separator: {e}"))?;

    // System Proxy toggle - use MenuItem with circle indicator instead of CheckMenuItem
    let sys_proxy_label = if params.sys_proxy_enabled {
        format!("● {}", params.sys_proxy_text)
    } else {
        format!("○ {}", params.sys_proxy_text)
    };
    let sys_proxy_i = MenuItem::with_id(
        &app,
        "toggle_sysproxy",
        &sys_proxy_label,
        true,
        None::<&str>,
    )
    .map_err(|e| format!("Failed to create sys proxy item: {e}"))?;

    // TUN Mode toggle - use MenuItem with circle indicator instead of CheckMenuItem
    let (tun_label, can_toggle) = tun_item_state(&params.tun_text, tray_tun_shown_enabled(&app));
    let tun_i = MenuItem::with_id(&app, "toggle_tun", &tun_label, can_toggle, None::<&str>)
        .map_err(|e| format!("Failed to create tun item: {e}"))?;

    // Mode items - use MenuItem with circle indicator
    let mode_sep = PredefinedMenuItem::separator(&app)
        .map_err(|e| format!("Failed to create separator: {e}"))?;
    let rule_label = if params.current_mode.to_lowercase() == "rule" {
        format!("● {}", params.rule_text)
    } else {
        format!("○ {}", params.rule_text)
    };
    let global_label = if params.current_mode.to_lowercase() == "global" {
        format!("● {}", params.global_text)
    } else {
        format!("○ {}", params.global_text)
    };
    let direct_label = if params.current_mode.to_lowercase() == "direct" {
        format!("● {}", params.direct_text)
    } else {
        format!("○ {}", params.direct_text)
    };
    let rule_i = MenuItem::with_id(&app, "mode_rule", &rule_label, true, None::<&str>)
        .map_err(|e| format!("Failed to create rule item: {e}"))?;
    let global_i = MenuItem::with_id(&app, "mode_global", &global_label, true, None::<&str>)
        .map_err(|e| format!("Failed to create global item: {e}"))?;
    let direct_i = MenuItem::with_id(&app, "mode_direct", &direct_label, true, None::<&str>)
        .map_err(|e| format!("Failed to create direct item: {e}"))?;

    // Build main menu items
    let mut builder = MenuBuilder::new(&app)
        .item(&show_i)
        .item(&sep1)
        .item(&sys_proxy_i)
        .item(&tun_i)
        .item(&mode_sep)
        .item(&rule_i)
        .item(&global_i)
        .item(&direct_i);

    // Build Copy Proxy Env menu item
    let env_sep = PredefinedMenuItem::separator(&app)
        .map_err(|e| format!("Failed to create separator: {e}"))?;
    let copy_env_i = MenuItem::with_id(&app, "copy_env", &params.copy_env_text, true, None::<&str>)
        .map_err(|e| format!("Failed to create copy env item: {e}"))?;

    builder = builder.item(&env_sep).item(&copy_env_i);
    if let Some(menu) = kernel_submenu(&app, &params.kernel_switch_text, families.as_ref()) {
        builder = builder.item(&menu);
    }

    // Build separate Subscriptions and Proxies submenus
    let has_configs = !params.configs.is_empty();
    let has_proxies = !params.proxy_groups.is_empty();

    if has_configs || has_proxies {
        let sub_sep = PredefinedMenuItem::separator(&app)
            .map_err(|e| format!("Failed to create separator: {e}"))?;
        builder = builder.item(&sub_sep);

        // Build Subscriptions submenu
        if has_configs {
            let mut sub_menu_builder = SubmenuBuilder::new(&app, &params.subscriptions_text);

            for config in &params.configs {
                let sub_label = if config.is_active {
                    format!("● {}", config.name)
                } else {
                    format!("○ {}", config.name)
                };
                let switch_id = format!("sub_{}", config.name);
                let item = MenuItem::with_id(&app, &switch_id, &sub_label, true, None::<&str>)
                    .map_err(|e| format!("Failed to create subscription item: {e}"))?;
                sub_menu_builder = sub_menu_builder.item(&item);
            }

            let subscriptions_submenu = sub_menu_builder
                .build()
                .map_err(|e| format!("Failed to build subscriptions submenu: {e}"))?;
            builder = builder.item(&subscriptions_submenu);
        }

        // Build Proxies submenu (only show nodes from active subscription)
        if has_proxies {
            let mut proxy_menu_builder = SubmenuBuilder::new(&app, &params.proxies_text);

            for group in &params.proxy_groups {
                for proxy in group.proxies.iter().take(15) {
                    let id = format!("proxy_{}:{}", group.name, proxy.name);
                    let is_current = proxy.name == group.now;
                    let proxy_label = if is_current {
                        format!("● {}", proxy.name)
                    } else {
                        format!("○ {}", proxy.name)
                    };
                    let item = MenuItem::with_id(&app, &id, &proxy_label, true, None::<&str>)
                        .map_err(|e| format!("Failed to create proxy item: {e}"))?;
                    proxy_menu_builder = proxy_menu_builder.item(&item);
                }
            }

            let proxies_submenu = proxy_menu_builder
                .build()
                .map_err(|e| format!("Failed to build proxies submenu: {e}"))?;
            builder = builder.item(&proxies_submenu);
        }
    }

    // Separator and Quit
    let sep2 = PredefinedMenuItem::separator(&app)
        .map_err(|e| format!("Failed to create separator: {e}"))?;
    let quit_i = MenuItem::with_id(&app, "quit", &params.quit_text, true, None::<&str>)
        .map_err(|e| format!("Failed to create quit item: {e}"))?;

    builder = builder.item(&sep2).item(&quit_i);

    // Build menu
    let menu = builder
        .build()
        .map_err(|e| format!("Failed to build menu: {e}"))?;

    tray.set_menu(Some(menu))
        .map_err(|e| format!("Failed to set tray menu: {e}"))?;

    let previous = crate::backend_event::lock_best_effort(&state.1).replace(FullMenuTun {
        item: tun_i,
        label: params.tun_text,
    });
    drop(previous);
    // A PATCH may have completed while the submenus were being built.
    repaint_full_menu_tun(&app);

    Ok(())
}

/// Keep the webview's submenus when present. Serialize native TUN repaints
/// with full-menu installation, without queuing a stale value or item.
pub(crate) fn rebuild_tray_menu_from_state_if_lightweight(app: &AppHandle) {
    if app.get_webview_window("main").is_none() {
        rebuild_tray_menu_from_state(app);
    } else {
        let handle = app.clone();
        let _ = app.run_on_main_thread(move || {
            if let Some(session) = tray_families(&handle).filter(|f| !f.has_controller) {
                let _ = install_session_menu(&handle, &session);
            } else {
                repaint_full_menu_tun(&handle);
            }
        });
    }
}

/// Update just the toggle states (lightweight update)
#[tauri::command]
#[allow(clippy::needless_pass_by_value)]
pub fn update_tray_toggle_states(
    app: AppHandle,
    sys_proxy_enabled: bool,
    tun_enabled: bool,
    current_mode: String,
) -> Result<(), String> {
    // Update internal state
    let state = app.state::<TrayState>();
    if let Ok(mut guard) = state.0.lock() {
        guard.sys_proxy_enabled = sys_proxy_enabled;
        guard.tun_enabled = tun_enabled;
        guard.current_mode = current_mode;
    }

    Ok(())
}

/// Rebuild tray menu from current `TrayState` (works without WebView/frontend).
/// Used when tray operations happen in lightweight mode or when the frontend
/// is not available to provide full menu data.
#[allow(clippy::doc_markdown)]
pub(crate) fn rebuild_tray_menu_from_state(app: &AppHandle) {
    let families = tray_families(app);
    if let Some(session) = families.as_ref().filter(|f| !f.has_controller) {
        let _ = install_session_menu(app, session);
        return;
    }
    let tray_state = app.state::<TrayState>();
    let guard = tray_state
        .0
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let sys_on = guard.sys_proxy_enabled;
    let mode = if guard.current_mode.is_empty() {
        "rule".to_owned()
    } else {
        guard.current_mode.clone()
    };
    let labels = guard.labels.clone();
    drop(guard);
    // The TUN label answers the state the tray item displays (see
    // `tray_tun_shown_enabled`), not the frontend-fed menu state: this
    // rebuild is the lightweight-mode path, where no frontend ever
    // refreshes that state, so an override hot-reload would leave the
    // label claiming the opposite of what the running core (and the
    // tray icon) say. Computed after the guard is dropped: it locks the
    // settings and core state and can touch the filesystem, and holding
    // `TrayState` across that would order this lock before both.
    let tun_on = tray_tun_shown_enabled(app);

    let tray = match app.tray_by_id("main") {
        Some(t) => t,
        None => return,
    };

    let show_i = match MenuItem::with_id(app, "show", &labels.show, true, None::<&str>) {
        Ok(i) => i,
        Err(_) => return,
    };
    let sep1 = match PredefinedMenuItem::separator(app) {
        Ok(s) => s,
        Err(_) => return,
    };

    let sys_label = if sys_on {
        format!("● {}", labels.sys_proxy)
    } else {
        format!("○ {}", labels.sys_proxy)
    };
    let sys_i = match MenuItem::with_id(app, "toggle_sysproxy", &sys_label, true, None::<&str>) {
        Ok(i) => i,
        Err(_) => return,
    };

    let (tun_label, can_toggle) = tun_item_state(&labels.tun_mode, tun_on);
    let tun_i = match MenuItem::with_id(app, "toggle_tun", &tun_label, can_toggle, None::<&str>) {
        Ok(i) => i,
        Err(_) => return,
    };

    let mode_sep = match PredefinedMenuItem::separator(app) {
        Ok(s) => s,
        Err(_) => return,
    };
    let rule_label = if mode.to_lowercase() == "rule" {
        format!("● {}", labels.rule)
    } else {
        format!("○ {}", labels.rule)
    };
    let global_label = if mode.to_lowercase() == "global" {
        format!("● {}", labels.global)
    } else {
        format!("○ {}", labels.global)
    };
    let direct_label = if mode.to_lowercase() == "direct" {
        format!("● {}", labels.direct)
    } else {
        format!("○ {}", labels.direct)
    };
    let rule_i = match MenuItem::with_id(app, "mode_rule", &rule_label, true, None::<&str>) {
        Ok(i) => i,
        Err(_) => return,
    };
    let global_i = match MenuItem::with_id(app, "mode_global", &global_label, true, None::<&str>) {
        Ok(i) => i,
        Err(_) => return,
    };
    let direct_i = match MenuItem::with_id(app, "mode_direct", &direct_label, true, None::<&str>) {
        Ok(i) => i,
        Err(_) => return,
    };

    // Copy Proxy Env menu item
    let env_sep = match PredefinedMenuItem::separator(app) {
        Ok(s) => s,
        Err(_) => return,
    };
    let copy_env_i = match MenuItem::with_id(app, "copy_env", &labels.copy_env, true, None::<&str>)
    {
        Ok(i) => i,
        Err(_) => return,
    };

    let sep2 = match PredefinedMenuItem::separator(app) {
        Ok(s) => s,
        Err(_) => return,
    };
    let quit_i = match MenuItem::with_id(app, "quit", &labels.quit, true, None::<&str>) {
        Ok(i) => i,
        Err(_) => return,
    };

    let mut builder = MenuBuilder::new(app)
        .item(&show_i)
        .item(&sep1)
        .item(&sys_i)
        .item(&tun_i)
        .item(&mode_sep)
        .item(&rule_i)
        .item(&global_i)
        .item(&direct_i)
        .item(&env_sep)
        .item(&copy_env_i);
    if let Some(menu) = kernel_submenu(app, &labels.kernel_switch, families.as_ref()) {
        builder = builder.item(&menu);
    }
    let menu = builder.item(&sep2).item(&quit_i).build();

    if let Ok(m) = menu {
        let _ = tray.set_menu(Some(m));
    }
}

#[cfg(test)]
#[path = "tray_tests.rs"]
mod tray_tests;
