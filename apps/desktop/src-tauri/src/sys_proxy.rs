use std::net::IpAddr;
use std::path::PathBuf;
#[cfg(any(target_os = "macos", target_os = "linux"))]
use std::process::Command;
use tauri::command;
use tauri::AppHandle;
use tauri::Manager as _;
use zephyr_kernel::control::ProxyEndpoint;

#[cfg(target_os = "windows")]
use std::ptr;
#[cfg(target_os = "windows")]
use windows_sys::Win32::Networking::WinInet::{
    InternetSetOptionW, INTERNET_OPTION_REFRESH, INTERNET_OPTION_SETTINGS_CHANGED,
};

#[cfg(target_os = "windows")]
use winreg::enums::HKEY_CURRENT_USER;
#[cfg(target_os = "windows")]
use winreg::RegKey;

// ── System Proxy Ownership Guard ─────────────────────────────────────────
//
// When Zephyr enables the system proxy, it writes an ownership marker file
// (`.sys-proxy-ownership`) to the app data directory containing the server
// address. On every periodic sync (10 s), if the marker exists but the system
// proxy has been disabled by an external program, Zephyr automatically
// re-enables it. On normal exit the marker is deleted together with the proxy.
// If the app crashes, the marker persists and the proxy is restored on next
// launch.

/// Name of the ownership marker file (stored in app data dir).
const OWNERSHIP_FILE: &str = ".sys-proxy-ownership";

/// Return the path to the ownership marker file.
fn ownership_path(app: &AppHandle) -> Option<PathBuf> {
    crate::core_manager::resolve_app_paths(app)
        .ok()
        .map(|p| p.app_data_dir.join(OWNERSHIP_FILE))
}

/// Write the ownership marker with the given server address. Returns
/// whether the marker was written.
fn write_ownership(app: &AppHandle, server: &str) -> bool {
    let Some(path) = ownership_path(app) else {
        return false;
    };
    match std::fs::write(&path, server) {
        Ok(()) => true,
        Err(e) => {
            emit_warn!(
                System,
                SYS_PROXY_FAILED,
                "Failed to write proxy ownership marker: {e}"
            );
            false
        }
    }
}

/// Delete the ownership marker file.
fn remove_ownership(app: &AppHandle) {
    if let Some(path) = ownership_path(app) {
        let _ = std::fs::remove_file(path);
    }
}

/// Read the server address from the ownership marker, if it exists.
#[must_use]
pub fn read_ownership(app: &AppHandle) -> Option<String> {
    let path = ownership_path(app)?;
    std::fs::read_to_string(path)
        .ok()
        .filter(|s| !s.trim().is_empty())
}

/// Check whether Zephyr currently owns the system proxy (marker exists).
#[must_use]
pub fn has_ownership(app: &AppHandle) -> bool {
    read_ownership(app).is_some()
}

/// Native profiles cannot inherit a managed system proxy. An unreadable or
/// malformed marker is an unresolved obligation, including a dangling link.
pub(crate) fn ownership_absent(app: &AppHandle) -> bool {
    ownership_path(app).is_some_and(|path| {
        path.symlink_metadata()
            .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
    })
}

/// A wake may observe a foreign proxy, but must never restore or adopt it.
/// Without a marker there is no Zephyr proxy obligation to reconcile.
pub(crate) fn wake_matches(app: &AppHandle, proxy: Option<ProxyEndpoint>) -> bool {
    ownership_path(app)
        .is_some_and(|path| check_wake_marker(&path, proxy, collect_active_sys_proxy_endpoints))
}

fn check_wake_marker(
    path: &std::path::Path,
    proxy: Option<ProxyEndpoint>,
    active: impl FnOnce() -> Option<Vec<String>>,
) -> bool {
    let marker = || match path.symlink_metadata() {
        Ok(meta) if meta.is_file() && meta.len() <= 512 => std::fs::read_to_string(path).map(Some),
        Ok(_) => Err(std::io::ErrorKind::InvalidData.into()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    };
    let owned = match marker() {
        Ok(None) => return true,
        Ok(Some(server)) => server,
        Err(_) => return false,
    };
    let Some(endpoint) = proxy.filter(|p| p.port != 0 && p.scheme.serves_http()) else {
        return false;
    };
    owned == endpoint.host_port()
        && active().is_some_and(|addresses| all_active_endpoints_owned(&addresses, &owned))
        && marker().is_ok_and(|after| after.as_ref() == Some(&owned))
}

/// Restore the system proxy Zephyr owns (the ownership marker exists).
/// Called during startup (crash recovery) and during periodic guard checks.
///
/// `server` is the address the running core listens on, when the caller
/// read one. The marker keeps the address of the core that set the proxy;
/// a later core can listen elsewhere (the profile's port changed on disk
/// before an administrator relaunch or a restart), and restoring the old
/// address would send other applications to a closed port. Without it the
/// marker's address is used.
///
/// `bypass` is the list of hosts the proxy skips, joined as
/// [`enable_sysproxy`] takes it; `None` keeps that command's default.
#[command]
#[allow(clippy::needless_pass_by_value)]
pub fn restore_sys_proxy(
    app: AppHandle,
    server: Option<String>,
    bypass: Option<String>,
) -> Result<(), String> {
    // Held through the exit check and the enable, and by the relaunch's
    // suspend: a restore that passed the check finishes before the suspend
    // turns the proxy off, so the suspend is the last change before the core
    // stops.
    let _transition = proxy_transition_lock();
    // Shutting down (quit, or the administrator relaunch, which turns the proxy
    // off on purpose and leaves the marker for the next instance): a guard
    // check still in flight must not turn it back on toward a stopped core.
    if app
        .try_state::<crate::ExplicitExitFlag>()
        .is_some_and(|flag| flag.0.load(std::sync::atomic::Ordering::SeqCst))
    {
        return Ok(());
    }
    let owned = read_ownership(&app).ok_or("No proxy ownership marker found")?;
    let target = restore_target(&owned, server.as_deref());
    enable_sysproxy(app, target, bypass)?;
    Ok(())
}

/// The address a restore applies: the running core's when the caller gave
/// one, otherwise the one recorded in the ownership marker.
fn restore_target(owned: &str, current: Option<&str>) -> String {
    current
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| owned.trim())
        .to_owned()
}

/// Serializes a restore of the system proxy with the administrator
/// relaunch's suspend of it.
fn proxy_transition_lock() -> std::sync::MutexGuard<'static, ()> {
    static TRANSITION: std::sync::Mutex<()> = std::sync::Mutex::new(());
    TRANSITION
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Clean up the ownership marker on normal exit.
pub fn cleanup_ownership(app: &AppHandle) {
    remove_ownership(app);
}

// ── Proxy validation ────────────────────────────────────────────────────
/// This prevents proxy hijacking by ensuring only loopback addresses are allowed.
fn validate_proxy_server(server: &str) -> Result<(), String> {
    if server.is_empty() {
        return Err("Proxy server address cannot be empty".to_owned());
    }
    if server.len() > 512 {
        return Err("Proxy server address too long".to_owned());
    }
    if server.contains('\n') || server.contains('\r') || server.contains('\0') {
        return Err("Proxy server address contains invalid characters".to_owned());
    }

    // Parse host and port from server string
    let (host, port_str) = parse_host_port(server)?;

    // Reject port 0 — OS would assign a random port, causing confusion
    if port_str == "0" {
        return Err("Port 0 is not allowed (OS would assign a random port)".to_owned());
    }

    // Validate that host is a loopback address
    // First try to parse as IP address directly
    if let Ok(ip) = host.parse::<IpAddr>() {
        if !ip.is_loopback() {
            return Err(
                "Only loopback addresses (127.0.0.1, ::1) are allowed for security reasons"
                    .to_owned(),
            );
        }
        return Ok(());
    }

    // Handle special hostname cases
    let host_lower = host.to_lowercase();
    if host_lower == "localhost" {
        return Ok(());
    }

    // Reject any other hostname that's not localhost
    // This prevents attacks like "127.0.0.1.evil.com"
    Err(format!(
        "Invalid proxy host '{host}': only localhost, 127.0.0.1, or ::1 are allowed"
    ))
}

/// Parse host and port from a proxy server string.
/// Handles formats: "host:port", "[ipv6]:port", "localhost:port"
fn parse_host_port(server: &str) -> Result<(String, String), String> {
    if server.is_empty() {
        return Err("Proxy server address cannot be empty".to_owned());
    }

    // Handle IPv6 literal with port, e.g. [::1]:8080
    if server.starts_with('[') {
        if let Some(end_bracket) = server.rfind(']') {
            let host = server[1..end_bracket].to_owned();
            let remainder = &server[end_bracket + 1..];
            if let Some(port_str) = remainder.strip_prefix(':') {
                let port = port_str.trim().to_owned();
                if !port.is_empty() {
                    // Validate port is a valid number
                    if port.parse::<u16>().is_err() {
                        return Err(format!("Invalid port number: {port}"));
                    }
                    return Ok((host, port));
                }
            }
        }
        return Err("Invalid IPv6 proxy format, expected [host]:port".to_owned());
    }

    // Handle IPv4 or hostname
    if let Some(last_colon) = server.rfind(':') {
        let host = server[..last_colon].trim().to_owned();
        let port = server[last_colon + 1..].trim().to_owned();
        if !host.is_empty() && !port.is_empty() {
            // Validate port is a valid number
            if port.parse::<u16>().is_err() {
                return Err(format!("Invalid port number: {port}"));
            }
            return Ok((host, port));
        }
    }

    Err("Invalid proxy server format, expected host:port".to_owned())
}

#[cfg(target_os = "macos")]
fn run_networksetup(args: &[&str]) -> Result<(), String> {
    let status = Command::new("networksetup")
        .args(args)
        .status()
        .map_err(|e| format!("Failed to execute networksetup: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("networksetup failed: {:?}", args))
    }
}

/// Dynamically get all network services from macOS
#[cfg(target_os = "macos")]
fn get_network_services() -> Vec<String> {
    let output = match Command::new("networksetup")
        .arg("-listallnetworkservices")
        .output()
    {
        Ok(out) => out,
        Err(_) => return vec!["Wi-Fi".to_owned(), "Ethernet".to_owned()],
    };

    if !output.status.success() {
        return vec!["Wi-Fi".to_owned(), "Ethernet".to_owned()];
    }

    let text = String::from_utf8_lossy(&output.stdout);
    let mut services = Vec::new();

    for (i, line) in text.lines().enumerate() {
        // Skip the first line (it's a comment like "An asterisk (*) denotes...")
        if i == 0 {
            continue;
        }

        let trimmed = line.trim();

        // Skip empty lines and disabled services (marked with *)
        if trimmed.is_empty() || trimmed.starts_with('*') {
            continue;
        }

        services.push(trimmed.to_owned());
    }

    // Fallback to defaults if no services found
    if services.is_empty() {
        return vec!["Wi-Fi".to_owned(), "Ethernet".to_owned()];
    }

    services
}

#[cfg(target_os = "macos")]
fn apply_networksetup_for_services<F>(mut op: F) -> Result<(), String>
where
    F: FnMut(&str) -> Result<(), String>,
{
    let services = get_network_services();
    let mut last_err: Option<String> = None;
    let mut any_success = false;
    for service in &services {
        match op(service) {
            Ok(_) => any_success = true,
            Err(err) => last_err = Some(err),
        }
    }
    if any_success {
        Ok(())
    } else {
        Err(last_err.unwrap_or_else(|| "No network services available".to_owned()))
    }
}

#[cfg(target_os = "linux")]
fn is_cmd_available(cmd: &str) -> bool {
    Command::new(cmd).arg("--help").output().is_ok()
}

#[cfg(target_os = "linux")]
fn get_kde_cmd() -> Option<(&'static str, &'static str)> {
    if is_cmd_available("kwriteconfig6") {
        Some(("kwriteconfig6", "kreadconfig6"))
    } else if is_cmd_available("kwriteconfig5") {
        Some(("kwriteconfig5", "kreadconfig5"))
    } else {
        None
    }
}

#[cfg(target_os = "linux")]
fn has_gnome() -> bool {
    Command::new("gsettings")
        .arg("get")
        .arg("org.gnome.system.proxy")
        .arg("mode")
        .output()
        .is_ok()
}

#[cfg(target_os = "linux")]
fn has_xfce() -> bool {
    is_cmd_available("xfconf-query")
}

/// Run a gsettings command and return whether it succeeded.
#[cfg(target_os = "linux")]
fn gsettings_set(schema: &str, key: &str, value: &str) -> bool {
    Command::new("gsettings")
        .args(["set", schema, key, value])
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// Enable system proxy on GNOME desktop environment.
/// Returns true if all settings were applied successfully.
#[cfg(target_os = "linux")]
fn enable_gnome_proxy(host: &str, port: &str, bypass: Option<&str>) -> bool {
    let mut ok = true;

    // Configure all proxy details atomically
    ok &= gsettings_set("org.gnome.system.proxy.http", "host", host);
    if ok {
        ok &= gsettings_set("org.gnome.system.proxy.http", "port", port);
    }
    if ok {
        ok &= gsettings_set("org.gnome.system.proxy.https", "host", host);
    }
    if ok {
        ok &= gsettings_set("org.gnome.system.proxy.https", "port", port);
    }
    if ok {
        ok &= gsettings_set("org.gnome.system.proxy.socks", "host", host);
    }
    if ok {
        ok &= gsettings_set("org.gnome.system.proxy.socks", "port", port);
    }

    // Set bypass list if provided
    if ok {
        if let Some(bp) = bypass {
            let hosts: Vec<String> = bp
                .split(',')
                .map(|h| h.trim().to_owned())
                .filter(|h| {
                    !h.is_empty()
                        && !h.contains('\'')
                        && !h.contains('\\')
                        && !h.chars().any(char::is_control)
                })
                .map(|h| format!("'{h}'"))
                .collect();

            // An empty list is the user's choice to skip nothing.
            let formatted_bp = format!("[{}]", hosts.join(", "));
            ok &= gsettings_set("org.gnome.system.proxy", "ignore-hosts", &formatted_bp);
        }
    }

    // Only enable the proxy mode if all previous settings succeeded
    if ok {
        if let Ok(status) = Command::new("gsettings")
            .args(["set", "org.gnome.system.proxy", "mode", "manual"])
            .status()
        {
            return status.success();
        }
    } else {
        // Rollback: disable proxy mode if settings failed
        let _ = Command::new("gsettings")
            .args(["set", "org.gnome.system.proxy", "mode", "none"])
            .status();
        emit_warn!(
            System,
            SYS_PROXY_FAILED,
            "Failed to set all GNOME proxy settings, rolling back"
        );
    }
    false
}

/// Local network addresses each platform skips when "ignore local network
/// addresses" is on, in that platform's own syntax. Mirrors `LOCAL_BYPASS`
/// in `src/ui/sysproxy-bypass.js`; keep the two in step.
#[cfg(target_os = "windows")]
const LOCAL_BYPASS: &[&str] = &[
    "<local>",
    "localhost",
    "127.*",
    "10.*",
    "172.16.*",
    "172.17.*",
    "172.18.*",
    "172.19.*",
    "172.20.*",
    "172.21.*",
    "172.22.*",
    "172.23.*",
    "172.24.*",
    "172.25.*",
    "172.26.*",
    "172.27.*",
    "172.28.*",
    "172.29.*",
    "172.30.*",
    "172.31.*",
    "192.168.*",
];
#[cfg(target_os = "macos")]
const LOCAL_BYPASS: &[&str] = &[
    "localhost",
    "127.0.0.1",
    "127.0.0.0/8",
    "10.0.0.0/8",
    "172.16.0.0/12",
    "192.168.0.0/16",
    "*.local",
    "169.254/16",
];
#[cfg(not(any(target_os = "windows", target_os = "macos")))]
const LOCAL_BYPASS: &[&str] = &[
    "localhost",
    "127.0.0.0/8",
    "::1",
    "10.0.0.0/8",
    "172.16.0.0/12",
    "192.168.0.0/16",
];

#[cfg(target_os = "windows")]
const BYPASS_SEPARATOR: &str = ";";
#[cfg(not(target_os = "windows"))]
const BYPASS_SEPARATOR: &str = ",";

/// The bypass string [`enable_sysproxy`] takes, built from the saved
/// settings (`sys_proxy_bypass`, `sys_proxy_bypass_local`) the same way the
/// frontend's `buildBypassString` builds it: local addresses first when on
/// (absent means on), then the user's entries, repeats (any letter case)
/// dropped. Used where the backend enables the proxy on its own (the tray),
/// so a custom list is not reset to the default there.
pub(crate) fn bypass_from_settings(custom: &[String], include_local: Option<bool>) -> String {
    join_bypass(
        LOCAL_BYPASS,
        custom,
        include_local.unwrap_or(true),
        BYPASS_SEPARATOR,
    )
}

const MAX_CUSTOM_BYPASS_ENTRIES: usize = 500;

/// Whether a single custom bypass entry is safe to serialize into OS proxy
/// bypass settings (no separators, quotes, backslashes, whitespace, or control chars).
pub(crate) fn is_valid_bypass_entry(entry: &str) -> bool {
    !entry.is_empty()
        && entry.len() <= 256
        && !entry.chars().any(|c| {
            c.is_whitespace() || c.is_control() || matches!(c, ',' | ';' | '\'' | '"' | '\\')
        })
}

fn join_bypass(local: &[&str], custom: &[String], include_local: bool, sep: &str) -> String {
    let locals = local.iter().copied().filter(|_| include_local);
    let sanitized_custom = custom
        .iter()
        .map(|s| s.trim())
        .filter(|s| is_valid_bypass_entry(s))
        .take(MAX_CUSTOM_BYPASS_ENTRIES);
    let mut seen = std::collections::HashSet::new();
    let mut out: Vec<&str> = Vec::new();
    for entry in locals.chain(sanitized_custom) {
        let trimmed = entry.trim();
        if trimmed.is_empty() || !seen.insert(trimmed.to_ascii_lowercase()) {
            continue;
        }
        out.push(trimmed);
    }
    out.join(sep)
}

/// Enable system proxy on KDE desktop environment.
/// Returns true if all settings were applied successfully.
#[cfg(target_os = "linux")]
fn enable_kde_proxy(kwrite_cmd: &str, host: &str, port: &str, bypass: Option<&str>) -> bool {
    let mut ok = true;

    // KDE keeps the hosts the proxy skips in `NoProxyFor` (comma-separated).
    // Ensure `ReversedException=false` so the list is always treated as a bypass
    // list rather than a proxy-only allowlist. `None` leaves both unchanged.
    if let Some(list) = bypass {
        ok &= Command::new(kwrite_cmd)
            .args([
                "--file",
                "kioslaverc",
                "--group",
                "Proxy Settings",
                "--key",
                "ReversedException",
                "--type",
                "bool",
                "false",
            ])
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if ok {
            ok &= Command::new(kwrite_cmd)
                .args([
                    "--file",
                    "kioslaverc",
                    "--group",
                    "Proxy Settings",
                    "--key",
                    "NoProxyFor",
                    list,
                ])
                .status()
                .map(|s| s.success())
                .unwrap_or(false);
        }
    }

    ok &= Command::new(kwrite_cmd)
        .args([
            "--file",
            "kioslaverc",
            "--group",
            "Proxy Settings",
            "--key",
            "httpProxy",
            &format!("http://{host}:{port}"),
        ])
        .status()
        .map(|s| s.success())
        .unwrap_or(false);

    if ok {
        ok &= Command::new(kwrite_cmd)
            .args([
                "--file",
                "kioslaverc",
                "--group",
                "Proxy Settings",
                "--key",
                "httpsProxy",
                &format!("http://{host}:{port}"),
            ])
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
    }

    if ok {
        ok &= Command::new(kwrite_cmd)
            .args([
                "--file",
                "kioslaverc",
                "--group",
                "Proxy Settings",
                "--key",
                "socksProxy",
                &format!("socks://{host}:{port}"),
            ])
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
    }

    if ok {
        if let Ok(status) = Command::new(kwrite_cmd)
            .args([
                "--file",
                "kioslaverc",
                "--group",
                "Proxy Settings",
                "--key",
                "ProxyType",
                "1",
            ])
            .status()
        {
            if status.success() {
                let _ = Command::new("dbus-send")
                    .args([
                        "--type=method_call",
                        "--dest=org.kde.KIODaemon",
                        "/KIODaemon",
                        "org.kde.KIODaemon.update",
                    ])
                    .status();
                let _ = Command::new("dbus-send")
                    .args([
                        "--type=method_call",
                        "--dest=org.kde.KWin",
                        "/KWin",
                        "org.kde.KWin.reconfigure",
                    ])
                    .status();
                return true;
            }
        }
    } else {
        // Rollback: disable proxy
        let _ = Command::new(kwrite_cmd)
            .args([
                "--file",
                "kioslaverc",
                "--group",
                "Proxy Settings",
                "--key",
                "ProxyType",
                "0",
            ])
            .status();
        emit_warn!(
            System,
            SYS_PROXY_FAILED,
            "Failed to set all KDE proxy settings, rolling back"
        );
    }
    false
}

/// Enable system proxy on XFCE desktop environment.
/// Returns true if all settings were applied successfully.
#[cfg(target_os = "linux")]
fn enable_xfce_proxy(host: &str, port: &str) -> bool {
    let proxy_addr = format!("{host}:{port}");
    let mut all_success = true;
    for proxy_type in &["HTTP", "HTTPS", "SOCKS"] {
        if let Ok(status) = Command::new("xfconf-query")
            .args([
                "-c",
                "xfce4-session",
                "-p",
                &format!("/proxies/{proxy_type}"),
                "-s",
                &proxy_addr,
                "-n",
                "-t",
                "string",
            ])
            .status()
        {
            if !status.success() {
                all_success = false;
            }
        } else {
            all_success = false;
        }
    }
    all_success
}

#[command]
#[allow(clippy::needless_pass_by_value)]
pub fn enable_sysproxy(
    app: AppHandle,
    server: String,
    bypass: Option<String>,
) -> Result<String, String> {
    #[cfg(target_os = "windows")]
    {
        validate_proxy_server(&server)?;
        let hkcu = RegKey::predef(HKEY_CURRENT_USER);
        let path = "Software\\Microsoft\\Windows\\CurrentVersion\\Internet Settings";
        let (key, _) = hkcu.create_subkey(path).map_err(|e| e.to_string())?;

        // 备份旧值
        let old_enable: u32 = key.get_value("ProxyEnable").unwrap_or(0);
        let old_server: String = key.get_value("ProxyServer").unwrap_or_default();
        let old_override: String = key.get_value("ProxyOverride").unwrap_or_default();

        let proxy_override = bypass.unwrap_or_else(|| "<local>;localhost;127.*;10.*;172.16.*;172.17.*;172.18.*;172.19.*;172.20.*;172.21.*;172.22.*;172.23.*;172.24.*;172.25.*;172.26.*;172.27.*;172.28.*;172.29.*;172.30.*;172.31.*;192.168.*".to_owned());

        // 原子性写入（失败时回滚）
        if let Err(e) = (|| -> Result<(), String> {
            key.set_value("ProxyEnable", &1u32)
                .map_err(|e| e.to_string())?;
            key.set_value("ProxyServer", &server)
                .map_err(|e| e.to_string())?;
            key.set_value("ProxyOverride", &proxy_override)
                .map_err(|e| e.to_string())?;
            Ok(())
        })() {
            let _ = key.set_value("ProxyEnable", &old_enable);
            let _ = key.set_value("ProxyServer", &old_server);
            let _ = key.set_value("ProxyOverride", &old_override);
            keep_ownership_if_active(&app, &server);
            return Err(format!("Failed to set proxy (rolled back): {e}"));
        }

        // SAFETY: InternetSetOptionW is called with null pointers and zero size for
        // INTERNET_OPTION_SETTINGS_CHANGED and INTERNET_OPTION_REFRESH, which is the
        // documented Microsoft pattern for notifying the system of proxy setting changes.
        #[allow(clippy::multiple_unsafe_ops_per_block)]
        unsafe {
            let res1 = InternetSetOptionW(
                ptr::null_mut(),
                INTERNET_OPTION_SETTINGS_CHANGED,
                ptr::null_mut(),
                0,
            );
            let res2 =
                InternetSetOptionW(ptr::null_mut(), INTERNET_OPTION_REFRESH, ptr::null_mut(), 0);
            if res1 == 0 || res2 == 0 {
                // The registry already points at this server, but nothing
                // records it as Zephyr's (no marker, no in-memory server), so
                // a later quit or relaunch would leave it toward a stopped
                // core: put the old values back, as for a failed write.
                let _ = key.set_value("ProxyEnable", &old_enable);
                let _ = key.set_value("ProxyServer", &old_server);
                let _ = key.set_value("ProxyOverride", &old_override);
                let _ = InternetSetOptionW(
                    ptr::null_mut(),
                    INTERNET_OPTION_SETTINGS_CHANGED,
                    ptr::null_mut(),
                    0,
                );
                let _ = InternetSetOptionW(
                    ptr::null_mut(),
                    INTERNET_OPTION_REFRESH,
                    ptr::null_mut(),
                    0,
                );
                keep_ownership_if_active(&app, &server);
                return Err("Failed to refresh system proxy settings (rolled back)".to_owned());
            }
        }

        write_ownership(&app, &server);
        *enabled_server_slot() = Some(server);
        Ok("System proxy enabled".to_owned())
    }

    #[cfg(target_os = "macos")]
    {
        let (host, port) = parse_host_port(&server)?;
        validate_proxy_server(&server)?;
        // `-setproxybypassdomains` takes each domain as its own argument, and
        // the word `Empty` to clear the list.
        let bypass_domains: Option<Vec<String>> = bypass.as_deref().map(|bp| {
            let domains: Vec<String> = bp
                .split(',')
                .map(|h| h.trim().to_owned())
                .filter(|h| !h.is_empty())
                .collect();
            if domains.is_empty() {
                vec!["Empty".to_owned()]
            } else {
                domains
            }
        });
        apply_networksetup_for_services(|service| {
            // Apply bypass domains before enabling proxy states so a failed
            // bypass write cannot leave HTTP/HTTPS/SOCKS enabled without
            // recording ownership.
            if let Some(ref domains) = bypass_domains {
                let mut args: Vec<&str> = vec!["-setproxybypassdomains", service];
                args.extend(domains.iter().map(String::as_str));
                run_networksetup(&args)?;
            }
            // HTTP 代理
            run_networksetup(&["-setwebproxy", service, &host, &port])?;
            run_networksetup(&["-setwebproxystate", service, "on"])?;
            // HTTPS 代理
            run_networksetup(&["-setsecurewebproxy", service, &host, &port])?;
            run_networksetup(&["-setsecurewebproxystate", service, "on"])?;
            // SOCKS 代理
            run_networksetup(&["-setsocksfirewallproxy", service, &host, &port])?;
            run_networksetup(&["-setsocksfirewallproxystate", service, "on"])?;
            Ok(())
        })?;
        write_ownership(&app, &server);
        Ok(format!("System proxy enabled on macOS (HTTP+HTTPS+SOCKS)"))
    }

    #[cfg(target_os = "linux")]
    {
        let (host, port) = parse_host_port(&server)?;
        validate_proxy_server(&server)?;

        let gnome_ok = has_gnome() && enable_gnome_proxy(&host, &port, bypass.as_deref());
        let kde_ok = get_kde_cmd()
            .is_some_and(|(cmd, _)| enable_kde_proxy(cmd, &host, &port, bypass.as_deref()));
        let xfce_ok = has_xfce() && enable_xfce_proxy(&host, &port);
        let success = gnome_ok || kde_ok || xfce_ok;

        if success {
            write_ownership(&app, &server);
            Ok("System proxy enabled on Linux".to_owned())
        } else {
            Err(
                "Failed to enable system proxy on Linux: no supported desktop environment found."
                    .to_owned(),
            )
        }
    }
}

/// Turn the Windows system proxy off without touching the ownership marker.
#[cfg(target_os = "windows")]
fn disable_windows_proxy() -> Result<(), String> {
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let path = "Software\\Microsoft\\Windows\\CurrentVersion\\Internet Settings";
    let (key, _) = hkcu.create_subkey(path).map_err(|e| e.to_string())?;

    key.set_value("ProxyEnable", &0u32)
        .map_err(|e| e.to_string())?;

    // SAFETY: Same as enable_sysproxy — InternetSetOptionW with null/zero params
    // is the documented pattern for refreshing proxy settings.
    #[allow(clippy::multiple_unsafe_ops_per_block)]
    unsafe {
        let res1 = InternetSetOptionW(
            ptr::null_mut(),
            INTERNET_OPTION_SETTINGS_CHANGED,
            ptr::null_mut(),
            0,
        );
        let res2 = InternetSetOptionW(ptr::null_mut(), INTERNET_OPTION_REFRESH, ptr::null_mut(), 0);
        if res1 == 0 || res2 == 0 {
            return Err("Failed to refresh system proxy settings".to_owned());
        }
    }
    Ok(())
}

#[command]
#[allow(clippy::needless_pass_by_value)]
pub fn disable_sysproxy(app: AppHandle) -> Result<String, String> {
    #[cfg(target_os = "windows")]
    {
        let result = disable_windows_proxy();
        // A failed refresh comes after `ProxyEnable` is already 0: the proxy
        // is off for the next reader, so Zephyr no longer owns it. Keeping the
        // marker would make the guard turn it back on. The same goes for a
        // proxy another program set right after ours went off: it is not
        // Zephyr's, and a marker left behind would restore ours once that
        // one is turned off. A registry that cannot be read says nothing
        // either way, and a proxy still pointing at ours means the disable
        // did not take, so in those cases the marker stays.
        let ours = enabled_server_slot()
            .clone()
            .or_else(|| read_ownership(&app));
        if disable_releases_ownership(&windows_proxy_read(), ours.as_deref()) {
            remove_ownership(&app);
            *enabled_server_slot() = None;
        }
        result?;
        Ok("System proxy disabled".to_owned())
    }

    #[cfg(target_os = "macos")]
    {
        apply_networksetup_for_services(|service| {
            run_networksetup(&["-setwebproxystate", service, "off"])?;
            run_networksetup(&["-setsecurewebproxystate", service, "off"])?;
            run_networksetup(&["-setsocksfirewallproxystate", service, "off"])?;
            Ok(())
        })?;
        remove_ownership(&app);
        Ok("System proxy disabled on macOS".to_owned())
    }

    #[cfg(target_os = "linux")]
    {
        let mut success = false;
        if has_gnome() {
            if let Ok(status) = Command::new("gsettings")
                .args(["set", "org.gnome.system.proxy", "mode", "none"])
                .status()
            {
                if status.success() {
                    let _ = Command::new("gsettings")
                        .args([
                            "set",
                            "org.gnome.system.proxy",
                            "ignore-hosts",
                            "['localhost', '127.0.0.0/8', '::1']",
                        ])
                        .status();
                    success = true;
                }
            }
        }

        if let Some((kwrite_cmd, _)) = get_kde_cmd() {
            if let Ok(status) = Command::new(kwrite_cmd)
                .args([
                    "--file",
                    "kioslaverc",
                    "--group",
                    "Proxy Settings",
                    "--key",
                    "ProxyType",
                    "0",
                ])
                .status()
            {
                if status.success() {
                    let _ = Command::new("dbus-send")
                        .args([
                            "--type=method_call",
                            "--dest=org.kde.KIODaemon",
                            "/KIODaemon",
                            "org.kde.KIODaemon.update",
                        ])
                        .status();
                    let _ = Command::new("dbus-send")
                        .args([
                            "--type=method_call",
                            "--dest=org.kde.KWin",
                            "/KWin",
                            "org.kde.KWin.reconfigure",
                        ])
                        .status();
                    success = true;
                }
            }
        }

        if has_xfce() {
            // XFCE - remove all proxy types
            let mut all_success = true;
            for proxy_type in &["HTTP", "HTTPS", "SOCKS"] {
                if let Ok(status) = Command::new("xfconf-query")
                    .args([
                        "-c",
                        "xfce4-session",
                        "-p",
                        &format!("/proxies/{proxy_type}"),
                        "-r",
                    ])
                    .status()
                {
                    if !status.success() {
                        all_success = false;
                    }
                } else {
                    all_success = false;
                }
            }
            if all_success {
                success = true;
            }
        }

        if success {
            remove_ownership(&app);
            Ok("System proxy disabled on Linux".to_owned())
        } else {
            Err(
                "Failed to disable system proxy on Linux: no supported desktop environment found."
                    .to_owned(),
            )
        }
    }
}

// 供内部调用（如退出时清理）
pub fn clear_sys_proxy(app: &AppHandle) -> Result<(), String> {
    let result = disable_sysproxy(app.clone());
    // Always clean up ownership marker even if disable failed,
    // to avoid a stale marker triggering unwanted restore on next launch.
    cleanup_ownership(app);
    result.map(|_| ())
}

/// What [`suspend_sys_proxy`] does, from the ownership marker, the server
/// this process enabled, and the active system proxy (`None` when off).
#[cfg(any(target_os = "windows", test))]
#[derive(Debug, PartialEq, Eq)]
enum Suspend {
    /// Leave everything as it is.
    Nothing,
    /// Turn the proxy off; `Some` first writes that server as the marker.
    Disable(Option<String>),
    /// The active proxy is another program's: leave it on and drop the
    /// stale marker, so the next instance does not put Zephyr's back over it.
    DropMarker,
}

#[cfg(any(target_os = "windows", test))]
fn suspend_action(marker: Option<&str>, enabled: Option<&str>, active: Option<&str>) -> Suspend {
    match (marker.map(str::trim), active) {
        (Some(m), Some(a)) if a == m => Suspend::Disable(None),
        // The marker names an older server of this process when writing the
        // new one failed (a port change): the active proxy is still ours.
        (Some(_), Some(a)) if enabled == Some(a) => Suspend::Disable(Some(a.to_owned())),
        (Some(_), Some(_)) => Suspend::DropMarker,
        // Off already: the marker stays for the next instance, which turns
        // it back on as the guard would here.
        (Some(_), None) | (None, None) => Suspend::Nothing,
        // The marker write can fail while enabling (it only warns). If the
        // proxy this process enabled is still the system proxy, it is ours
        // all the same: try the marker once more so the next instance
        // restores it, and turn it off, since it is about to point at a
        // stopped core.
        (None, Some(a)) => match enabled {
            Some(e) if e == a => Suspend::Disable(Some(e.to_owned())),
            _ => Suspend::Nothing,
        },
    }
}

/// Why [`suspend_sys_proxy`] runs, which decides what it does when the proxy
/// is Zephyr's but its ownership marker cannot be written.
#[cfg(target_os = "windows")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SuspendFor {
    /// A relaunch into another instance, which starts right away: the proxy
    /// stays on, toward the address that instance starts its core on.
    Relaunch,
    /// Windows ending the session (sign-out, shutdown, restart): Zephyr may
    /// not run again for a long time, so the proxy goes off all the same and
    /// the next start leaves it off.
    Exit,
}

/// Turn the system proxy off for a restart into another instance or for the
/// end of the session, keeping the ownership marker so the next instance
/// restores it (the crash-recovery path). A proxy Zephyr does not own (no
/// marker, or another server active) is left alone.
#[cfg(target_os = "windows")]
pub fn suspend_sys_proxy(app: &AppHandle, reason: SuspendFor) -> Result<(), String> {
    let _transition = proxy_transition_lock();
    let marker = read_ownership(app);
    let enabled = enabled_server_slot().clone();
    // An unreadable registry is not an inactive proxy: assume it is still
    // the one Zephyr last set (or recorded), so it is turned off before the
    // core stops rather than left toward it.
    let active = windows_proxy_read().unwrap_or_else(|_| {
        enabled
            .clone()
            .or_else(|| marker.as_deref().map(|m| m.trim().to_owned()))
    });
    match suspend_action(marker.as_deref(), enabled.as_deref(), active.as_deref()) {
        Suspend::Nothing => Ok(()),
        Suspend::Disable(write) => {
            if let Some(server) = write {
                if !write_ownership(app, &server) {
                    // An older marker would have the next instance put back
                    // an older address.
                    remove_ownership(app);
                    match reason {
                        // Without a marker the next instance would leave the
                        // proxy off. Left on, it points at the same address
                        // the next instance starts its core on, so it works
                        // again then.
                        SuspendFor::Relaunch => {
                            emit_warn!(
                                System,
                                SYS_PROXY_FAILED,
                                "Leaving the system proxy on for the relaunch: its ownership could not be recorded"
                            );
                            return Ok(());
                        }
                        // Left on, it would point at a stopped core until
                        // Zephyr runs again, and no program using it could
                        // connect. Off, the next start does not turn it back on.
                        SuspendFor::Exit => {
                            emit_warn!(
                                System,
                                SYS_PROXY_FAILED,
                                "Turning the system proxy off on exit without recording its ownership: the next start leaves it off"
                            );
                        }
                    }
                }
            }
            // The marker stays as it is: removing and rewriting it could lose it.
            disable_windows_proxy()
        }
        Suspend::DropMarker => {
            remove_ownership(app);
            *enabled_server_slot() = None;
            Ok(())
        }
    }
}

/// The server this process last enabled as the Windows system proxy, kept
/// in memory so it is known even when the ownership marker could not be
/// written. Cleared when Zephyr turns the proxy off.
#[cfg(target_os = "windows")]
fn enabled_server_slot() -> std::sync::MutexGuard<'static, Option<String>> {
    static ENABLED_SERVER: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);
    ENABLED_SERVER
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The Windows system proxy server while the proxy is on, `None` when off
/// or when the registry cannot be read.
#[cfg(target_os = "windows")]
fn windows_active_proxy() -> Option<String> {
    windows_proxy_read().ok().flatten()
}

/// The Windows system proxy server while the proxy is on, `Ok(None)` when
/// off, and an error when the registry cannot be read (a missing value is
/// read as Windows reads it: off, or an empty server).
#[cfg(target_os = "windows")]
fn windows_proxy_read() -> Result<Option<String>, String> {
    fn or_missing<T>(value: std::io::Result<T>, missing: T) -> Result<T, String> {
        match value {
            Ok(v) => Ok(v),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(missing),
            Err(e) => Err(e.to_string()),
        }
    }
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let path = "Software\\Microsoft\\Windows\\CurrentVersion\\Internet Settings";
    let Some(key) = or_missing(hkcu.open_subkey(path).map(Some), None)? else {
        return Ok(None);
    };
    let enable: u32 = or_missing(key.get_value("ProxyEnable"), 0)?;
    if enable != 1 {
        return Ok(None);
    }
    or_missing(key.get_value("ProxyServer"), String::new()).map(Some)
}

/// Whether a disable leaves Zephyr without the system proxy, judged from the
/// registry read right after it: off, or now another program's proxy.
#[cfg(any(target_os = "windows", test))]
fn disable_releases_ownership(read: &Result<Option<String>, String>, ours: Option<&str>) -> bool {
    match read {
        Ok(None) => true,
        Ok(Some(active)) => ours.is_some_and(|server| server.trim() != active.trim()),
        Err(_) => false,
    }
}

/// After a failed enable whose rollback did not take, the registry may still
/// point at `server`: record it as Zephyr's, so quitting or relaunching turns
/// it off instead of leaving it toward a stopped core.
#[cfg(target_os = "windows")]
fn keep_ownership_if_active(app: &AppHandle, server: &str) {
    if windows_active_proxy().as_deref() == Some(server) {
        write_ownership(app, server);
        *enabled_server_slot() = Some(server.to_owned());
    }
}

/// Check whether Zephyr currently owns the system proxy (marker exists).
#[command]
#[must_use]
#[allow(clippy::needless_pass_by_value)]
pub fn has_sysproxy_ownership(app: AppHandle) -> bool {
    has_ownership(&app)
}

/// Normalize a proxy endpoint (`http://127.0.0.1:7890`, `socks://127.0.0.1:7890`,
/// `[::1]:7890`, `http://::1:7890`, etc.) into a canonical lowercase `host:port`
/// token so bracketed and unbracketed IPv6 endpoints compare equal.
fn normalize_proxy_endpoint(raw: &str) -> String {
    let lower = raw.trim().to_ascii_lowercase();
    let without_scheme = lower
        .strip_prefix("http://")
        .or_else(|| lower.strip_prefix("https://"))
        .or_else(|| lower.strip_prefix("socks5://"))
        .or_else(|| lower.strip_prefix("socks4://"))
        .or_else(|| lower.strip_prefix("socks://"))
        .unwrap_or(&lower)
        .trim_end_matches('/');
    if let Ok((host, port)) = parse_host_port(without_scheme) {
        return format!("{}:{}", host.to_ascii_lowercase(), port);
    }
    without_scheme.to_owned()
}

/// Whether the OS's currently active proxy configuration is completely owned by
/// Zephyr (every configured endpoint matches Zephyr's recorded endpoint).
fn proxy_endpoints_match(active: &str, owned: &str) -> bool {
    let norm_owned = normalize_proxy_endpoint(owned);
    if norm_owned.is_empty() {
        return false;
    }
    let norm_active = normalize_proxy_endpoint(active);
    if norm_active == norm_owned {
        return true;
    }
    // Windows ProxyServer may store per-protocol entries such as
    // `http=127.0.0.1:7890;https=127.0.0.1:7890`. Require EVERY configured
    // entry to match so a mixed configuration owned partly by another program
    // is never overwritten.
    let parts: Vec<&str> = active
        .split(';')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    !parts.is_empty()
        && parts.iter().all(|part| {
            part.split_once('=')
                .is_some_and(|(_, addr)| normalize_proxy_endpoint(addr) == norm_owned)
        })
}

/// Require at least one active endpoint and require every active endpoint across
/// protocols / network services to belong to Zephyr before claiming ownership.
fn all_active_endpoints_owned(endpoints: &[String], owned: &str) -> bool {
    !endpoints.is_empty()
        && endpoints
            .iter()
            .all(|endpoint| proxy_endpoints_match(endpoint, owned))
}

#[cfg(any(target_os = "macos", test))]
fn parse_macos_proxy_endpoint(text: &str) -> Option<String> {
    let mut enabled = false;
    let mut host = "";
    let mut port = "";

    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("Enabled:") {
            enabled = trimmed.contains("Yes");
        } else if let Some(val) = trimmed.strip_prefix("Server:") {
            host = val.trim();
        } else if let Some(val) = trimmed.strip_prefix("Port:") {
            port = val.trim();
        }
    }

    if enabled {
        if host.is_empty() || port.is_empty() || port == "0" {
            // Enabled with an unrecognized/empty target: record an empty entry
            // so ownership checks reject instead of silently skipping it.
            Some(String::new())
        } else {
            Some(format!("{host}:{port}"))
        }
    } else {
        None
    }
}

#[cfg(any(target_os = "macos", test))]
fn format_http_proxy_url(host: &str, port: &str) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("http://[{host}]:{port}")
    } else {
        format!("http://{host}:{port}")
    }
}

#[cfg(target_os = "linux")]
fn collect_gnome_endpoints(endpoints: &mut Vec<String>) -> bool {
    if !has_gnome() {
        return true;
    }
    let Ok(output) = Command::new("gsettings")
        .args(["get", "org.gnome.system.proxy", "mode"])
        .output()
    else {
        return false;
    };
    if !output.status.success() {
        // On non-GNOME systems (e.g. KDE) that have `gsettings` installed
        // without GNOME's proxy schemas, treat a missing schema as GNOME
        // absent so KDE/XFCE ownership checks still run.
        if String::from_utf8_lossy(&output.stderr).contains("No such schema") {
            return true;
        }
        return false;
    }
    let mode = String::from_utf8_lossy(&output.stdout);
    match mode.trim() {
        "'none'" => return true,
        "'manual'" => {}
        // Active PAC (`'auto'`) or unknown mode cannot be proven to be Zephyr's.
        _ => return false,
    }
    for proto in ["http", "https", "socks"] {
        let schema = format!("org.gnome.system.proxy.{proto}");
        let Ok(host_out) = Command::new("gsettings")
            .args(["get", &schema, "host"])
            .output()
        else {
            return false;
        };
        let Ok(port_out) = Command::new("gsettings")
            .args(["get", &schema, "port"])
            .output()
        else {
            return false;
        };
        if !host_out.status.success() || !port_out.status.success() {
            return false;
        }
        let host = String::from_utf8_lossy(&host_out.stdout)
            .trim()
            .trim_matches('\'')
            .to_owned();
        let port = String::from_utf8_lossy(&port_out.stdout)
            .trim()
            .trim_matches('\'')
            .to_owned();
        if !host.is_empty() && !port.is_empty() && port != "0" {
            endpoints.push(format!("{host}:{port}"));
        }
    }
    true
}

#[cfg(target_os = "linux")]
fn collect_kde_endpoints(endpoints: &mut Vec<String>) -> bool {
    let Some((_, kread_cmd)) = get_kde_cmd() else {
        return true;
    };
    let Ok(output) = Command::new(kread_cmd)
        .args([
            "--file",
            "kioslaverc",
            "--group",
            "Proxy Settings",
            "--key",
            "ProxyType",
        ])
        .output()
    else {
        return false;
    };
    if !output.status.success() {
        return false;
    }
    let ptype = String::from_utf8_lossy(&output.stdout);
    match ptype.trim() {
        "" | "0" => return true,
        "1" => {}
        // PAC / auto-detect / env proxy modes are active and not owned by Zephyr.
        _ => return false,
    }
    for key in ["httpProxy", "httpsProxy", "socksProxy"] {
        let Ok(proxy_output) = Command::new(kread_cmd)
            .args([
                "--file",
                "kioslaverc",
                "--group",
                "Proxy Settings",
                "--key",
                key,
            ])
            .output()
        else {
            return false;
        };
        if !proxy_output.status.success() {
            return false;
        }
        let proxy = String::from_utf8_lossy(&proxy_output.stdout)
            .trim()
            .to_owned();
        if !proxy.is_empty() {
            endpoints.push(proxy);
        }
    }
    true
}

#[cfg(target_os = "linux")]
fn collect_xfce_endpoints(endpoints: &mut Vec<String>) {
    if !has_xfce() {
        return;
    }
    for proxy_type in ["HTTP", "HTTPS", "SOCKS"] {
        let Ok(output) = Command::new("xfconf-query")
            .args([
                "-c",
                "xfce4-session",
                "-p",
                &format!("/proxies/{proxy_type}"),
            ])
            .output()
        else {
            continue;
        };
        if !output.status.success() {
            continue;
        }
        let proxy = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        if !proxy.is_empty() {
            endpoints.push(proxy);
        }
    }
}

/// Collect every active system proxy endpoint that `enable_sysproxy` would
/// overwrite on this OS so `is_sysproxy_owned_active` rejects mixed ownership.
/// Returns `None` if any query fails or an active non-manual proxy mode (such
/// as PAC) is detected, so ownership is never assumed from partial data.
fn collect_active_sys_proxy_endpoints() -> Option<Vec<String>> {
    #[cfg(target_os = "windows")]
    {
        windows_proxy_read().ok().map(|active| {
            active
                .into_iter()
                .filter(|s| !s.trim().is_empty())
                .collect()
        })
    }
    #[cfg(target_os = "macos")]
    {
        let mut endpoints = Vec::new();
        for service in get_network_services() {
            for flag in [
                "-getwebproxy",
                "-getsecurewebproxy",
                "-getsocksfirewallproxy",
            ] {
                let output = Command::new("networksetup")
                    .args([flag, &service])
                    .output()
                    .ok()?;
                if !output.status.success() {
                    return None;
                }
                let text = String::from_utf8_lossy(&output.stdout);
                if let Some(ep) = parse_macos_proxy_endpoint(&text) {
                    endpoints.push(ep);
                }
            }
        }
        Some(endpoints)
    }
    #[cfg(target_os = "linux")]
    {
        let mut endpoints = Vec::new();
        if !collect_gnome_endpoints(&mut endpoints) || !collect_kde_endpoints(&mut endpoints) {
            return None;
        }
        collect_xfce_endpoints(&mut endpoints);
        Some(endpoints)
    }
}

/// Whether the system proxy is currently enabled AND every active endpoint
/// points at Zephyr's own recorded proxy endpoint. Prevents reapplying bypass
/// preferences onto another program's active proxy when a stale ownership
/// marker remains or when another program modified HTTPS/SOCKS/another service.
#[command]
#[must_use]
#[allow(clippy::needless_pass_by_value)]
pub fn is_sysproxy_owned_active(app: AppHandle) -> bool {
    let Some(owned) = read_ownership(&app) else {
        return false;
    };
    let Some(endpoints) = collect_active_sys_proxy_endpoints() else {
        return false;
    };
    all_active_endpoints_owned(&endpoints, &owned)
}

#[must_use]
pub fn get_sys_proxy_address() -> Option<String> {
    #[cfg(target_os = "windows")]
    {
        let hkcu = RegKey::predef(HKEY_CURRENT_USER);
        let path = "Software\\Microsoft\\Windows\\CurrentVersion\\Internet Settings";
        if let Ok(key) = hkcu.open_subkey(path) {
            let enable: u32 = key.get_value("ProxyEnable").unwrap_or(0);
            if enable == 1 {
                if let Ok(server) = key.get_value::<String, _>("ProxyServer") {
                    if !server.is_empty() {
                        if server.contains("://") {
                            return Some(server);
                        }
                        return Some(format!("http://{server}"));
                    }
                }
            }
        }
        None
    }
    #[cfg(target_os = "macos")]
    {
        let services = get_network_services();
        for service in services {
            if let Ok(output) = Command::new("networksetup")
                .args(["-getwebproxy", &service])
                .output()
            {
                let text = String::from_utf8_lossy(&output.stdout);
                let mut enabled = false;
                let mut host = "";
                let mut port = "";

                for line in text.lines() {
                    let trimmed = line.trim();
                    if trimmed.starts_with("Enabled:") {
                        enabled = trimmed.contains("Yes");
                    } else if let Some(val) = trimmed.strip_prefix("Server:") {
                        host = val.trim();
                    } else if let Some(val) = trimmed.strip_prefix("Port:") {
                        port = val.trim();
                    }
                }

                if enabled && !host.is_empty() && !port.is_empty() {
                    return Some(format_http_proxy_url(host, port));
                }
            }
        }
        None
    }
    #[cfg(target_os = "linux")]
    {
        if has_gnome() {
            if let Ok(output) = Command::new("gsettings")
                .args(["get", "org.gnome.system.proxy", "mode"])
                .output()
            {
                let mode = String::from_utf8_lossy(&output.stdout).trim().to_owned();
                if mode == "'manual'" {
                    if let Ok(host_output) = Command::new("gsettings")
                        .args(["get", "org.gnome.system.proxy.http", "host"])
                        .output()
                    {
                        let host = String::from_utf8_lossy(&host_output.stdout)
                            .trim()
                            .trim_matches('\'')
                            .to_owned();
                        if !host.is_empty() {
                            if let Ok(port_output) = Command::new("gsettings")
                                .args(["get", "org.gnome.system.proxy.http", "port"])
                                .output()
                            {
                                let port = String::from_utf8_lossy(&port_output.stdout)
                                    .trim()
                                    .trim_matches('\'')
                                    .to_owned();
                                if !port.is_empty() {
                                    return Some(format!("http://{host}:{port}"));
                                }
                            }
                        }
                    }
                }
            }
        }

        if let Some((_, kread_cmd)) = get_kde_cmd() {
            if let Ok(output) = Command::new(kread_cmd)
                .args([
                    "--file",
                    "kioslaverc",
                    "--group",
                    "Proxy Settings",
                    "--key",
                    "ProxyType",
                ])
                .output()
            {
                let ptype = String::from_utf8_lossy(&output.stdout).trim().to_owned();
                if ptype == "1" {
                    if let Ok(proxy_output) = Command::new(kread_cmd)
                        .args([
                            "--file",
                            "kioslaverc",
                            "--group",
                            "Proxy Settings",
                            "--key",
                            "httpProxy",
                        ])
                        .output()
                    {
                        let proxy = String::from_utf8_lossy(&proxy_output.stdout)
                            .trim()
                            .to_owned();
                        if !proxy.is_empty() {
                            if proxy.starts_with("http://") || proxy.starts_with("https://") {
                                return Some(proxy);
                            }
                            return Some(format!("http://{proxy}"));
                        }
                    }
                }
            }
        }

        if has_xfce() {
            if let Ok(output) = Command::new("xfconf-query")
                .args(["-c", "xfce4-session", "-p", "/proxies/HTTP"])
                .output()
            {
                if output.status.success() {
                    let proxy = String::from_utf8_lossy(&output.stdout).trim().to_owned();
                    if !proxy.is_empty() {
                        if proxy.starts_with("http://") || proxy.starts_with("https://") {
                            return Some(proxy);
                        }
                        return Some(format!("http://{proxy}"));
                    }
                }
            }
        }

        None
    }
}

#[command]
pub fn get_sys_proxy() -> Result<bool, String> {
    #[cfg(target_os = "windows")]
    {
        let hkcu = RegKey::predef(HKEY_CURRENT_USER);
        let path = "Software\\Microsoft\\Windows\\CurrentVersion\\Internet Settings";
        let key = hkcu.open_subkey(path).map_err(|e| e.to_string())?;
        let enable: u32 = key.get_value("ProxyEnable").unwrap_or(0);
        Ok(enable == 1)
    }
    #[cfg(target_os = "macos")]
    {
        let services = get_network_services();
        for service in services {
            if let Ok(output) = Command::new("networksetup")
                .args(["-getsocksfirewallproxy", &service])
                .output()
            {
                let text = String::from_utf8_lossy(&output.stdout);
                if text
                    .lines()
                    .any(|line| line.trim().eq_ignore_ascii_case("Enabled: Yes"))
                {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }
    #[cfg(target_os = "linux")]
    {
        let mut is_active = false;

        if has_gnome() {
            if let Ok(output) = Command::new("gsettings")
                .arg("get")
                .arg("org.gnome.system.proxy")
                .arg("mode")
                .output()
            {
                let mode = String::from_utf8_lossy(&output.stdout).trim().to_owned();
                if mode == "'manual'" {
                    is_active = true;
                }
            }
        }

        if !is_active {
            if let Some((_, kread_cmd)) = get_kde_cmd() {
                if let Ok(output) = Command::new(kread_cmd)
                    .args([
                        "--file",
                        "kioslaverc",
                        "--group",
                        "Proxy Settings",
                        "--key",
                        "ProxyType",
                    ])
                    .output()
                {
                    let ptype = String::from_utf8_lossy(&output.stdout).trim().to_owned();
                    if ptype == "1" {
                        is_active = true;
                    }
                }
            }
        }

        if !is_active && has_xfce() {
            if let Ok(output) = Command::new("xfconf-query")
                .args(["-c", "xfce4-session", "-p", "/proxies/HTTP"])
                .output()
            {
                let out_str = String::from_utf8_lossy(&output.stdout).trim().to_owned();
                if !out_str.is_empty() && out_str != "false" {
                    is_active = true;
                }
            }
        }

        Ok(is_active)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn wake_requires_the_live_http_listener_and_a_stable_owner() -> std::io::Result<()> {
        let home = tempfile::tempdir()?;
        let marker = home.path().join(OWNERSHIP_FILE);
        let proxy = ProxyEndpoint::http(7890);
        let active = || Some(vec![proxy.host_port()]);
        assert!(check_wake_marker(&marker, None, || panic!("unowned")));
        std::fs::write(&marker, proxy.host_port())?;
        assert!(check_wake_marker(&marker, Some(proxy), active));
        for wrong in [
            None,
            Some(ProxyEndpoint::socks5h(7890)),
            Some(ProxyEndpoint::http(7891)),
        ] {
            assert!(!check_wake_marker(&marker, wrong, active));
        }
        for reply in [
            None,
            Some(Vec::new()),
            Some(vec![proxy.host_port(), "127.0.0.1:7891".into()]),
        ] {
            assert!(!check_wake_marker(&marker, Some(proxy), || reply));
        }
        assert!(!check_wake_marker(&marker, Some(proxy), || {
            std::fs::write(&marker, "127.0.0.1:7891").unwrap();
            active()
        }));
        assert_eq!(std::fs::read_to_string(&marker)?, "127.0.0.1:7891");
        std::fs::remove_file(&marker)?;
        std::fs::create_dir(&marker)?;
        assert!(!check_wake_marker(&marker, Some(proxy), active));
        Ok(())
    }

    #[test]
    fn restore_prefers_the_running_core_address() {
        assert_eq!(
            restore_target("127.0.0.1:7890", Some("127.0.0.1:7897")),
            "127.0.0.1:7897"
        );
    }

    #[test]
    fn restore_falls_back_to_the_marker_address() {
        assert_eq!(restore_target("127.0.0.1:7890\n", None), "127.0.0.1:7890");
        assert_eq!(
            restore_target("127.0.0.1:7890", Some("  ")),
            "127.0.0.1:7890"
        );
    }

    #[test]
    fn test_validate_proxy_loopback_ipv4() {
        assert!(validate_proxy_server("127.0.0.1:7890").is_ok());
    }

    #[test]
    fn test_validate_proxy_loopback_ipv6() {
        assert!(validate_proxy_server("[::1]:7890").is_ok());
    }

    #[test]
    fn test_validate_proxy_localhost() {
        assert!(validate_proxy_server("localhost:7890").is_ok());
    }

    #[test]
    fn test_validate_proxy_rejects_public_ip() {
        assert!(validate_proxy_server("8.8.8.8:7890").is_err());
        assert!(validate_proxy_server("192.168.1.1:7890").is_err());
        assert!(validate_proxy_server("10.0.0.1:7890").is_err());
    }

    #[test]
    fn test_validate_proxy_rejects_empty() {
        assert!(validate_proxy_server("").is_err());
    }

    #[test]
    fn test_validate_proxy_rejects_too_long() {
        let long_addr = "localhost:".to_owned() + &"a".repeat(600);
        assert!(validate_proxy_server(&long_addr).is_err());
    }

    #[test]
    fn test_validate_proxy_rejects_newlines() {
        assert!(validate_proxy_server("127.0.0.1:7890\nInjected: true").is_err());
        assert!(validate_proxy_server("127.0.0.1:7890\r\nEvil").is_err());
        assert!(validate_proxy_server("127.0.0.1:7890\0null").is_err());
    }

    #[test]
    fn test_validate_proxy_rejects_non_localhost_hostname() {
        assert!(validate_proxy_server("proxy.example.com:7890").is_err());
        assert!(validate_proxy_server("127.0.0.1.evil.com:7890").is_err());
    }

    #[test]
    fn test_validate_proxy_invalid_format() {
        assert!(validate_proxy_server("not-a-valid-address").is_err());
        assert!(validate_proxy_server(":7890").is_err());
        assert!(validate_proxy_server("127.0.0.1:").is_err());
        assert!(validate_proxy_server("127.0.0.1:abc").is_err());
    }

    #[test]
    fn test_parse_host_port_ipv4() {
        let (host, port) = parse_host_port("127.0.0.1:7890").unwrap();
        assert_eq!(host, "127.0.0.1");
        assert_eq!(port, "7890");
    }

    #[test]
    fn test_parse_host_port_ipv6() {
        let (host, port) = parse_host_port("[::1]:8080").unwrap();
        assert_eq!(host, "::1");
        assert_eq!(port, "8080");
    }

    #[test]
    fn test_parse_host_port_with_spaces() {
        let (host, port) = parse_host_port("  localhost : 7890  ").unwrap();
        assert_eq!(host, "localhost");
        assert_eq!(port, "7890");
    }

    #[test]
    fn test_parse_host_port_empty() {
        assert!(parse_host_port("").is_err());
    }

    #[test]
    fn test_parse_host_port_invalid_ipv6() {
        assert!(parse_host_port("[::1]").is_err());
        assert!(parse_host_port("[::1]:").is_err());
        assert!(parse_host_port("[::1]:abc").is_err());
    }

    #[test]
    fn suspend_disables_only_a_proxy_zephyr_owns() {
        const Z: &str = "127.0.0.1:7890";
        // Marker matches the active proxy: turn it off, keep the marker.
        assert_eq!(
            suspend_action(Some(Z), None, Some(Z)),
            Suspend::Disable(None)
        );
        assert_eq!(
            suspend_action(Some("127.0.0.1:7890\n"), None, Some(Z)),
            Suspend::Disable(None)
        );
        // The marker names an older server of this process (writing the new
        // one failed): the active proxy is still ours, so rewrite and turn off.
        assert_eq!(
            suspend_action(Some("127.0.0.1:7891"), Some(Z), Some(Z)),
            Suspend::Disable(Some(Z.to_owned()))
        );
        // Another program's proxy is active: leave it, drop the stale marker.
        assert_eq!(
            suspend_action(Some(Z), Some(Z), Some("127.0.0.1:1080")),
            Suspend::DropMarker
        );
        // Already off: nothing to turn off, the marker stays for the next instance.
        assert_eq!(suspend_action(Some(Z), Some(Z), None), Suspend::Nothing);
        // No marker, but this process enabled the active proxy: write it, turn it off.
        assert_eq!(
            suspend_action(None, Some(Z), Some(Z)),
            Suspend::Disable(Some(Z.to_owned()))
        );
        // No marker and not ours (or nothing enabled here): leave it alone.
        assert_eq!(
            suspend_action(None, Some(Z), Some("127.0.0.1:1080")),
            Suspend::Nothing
        );
        assert_eq!(suspend_action(None, None, Some(Z)), Suspend::Nothing);
        assert_eq!(suspend_action(None, None, None), Suspend::Nothing);
    }

    #[test]
    fn disable_keeps_the_marker_only_while_the_proxy_may_still_be_ours() {
        const Z: &str = "127.0.0.1:7890";
        assert!(disable_releases_ownership(&Ok(None), Some(Z)));
        assert!(disable_releases_ownership(&Ok(None), None));
        // Another program set its proxy right after ours went off.
        assert!(disable_releases_ownership(
            &Ok(Some("127.0.0.1:1080".to_owned())),
            Some(Z)
        ));
        // Still ours (the disable did not take), or ours is unknown.
        assert!(!disable_releases_ownership(
            &Ok(Some(Z.to_owned())),
            Some("127.0.0.1:7890\n")
        ));
        assert!(!disable_releases_ownership(&Ok(Some(Z.to_owned())), None));
        assert!(!disable_releases_ownership(
            &Err("read failed".to_owned()),
            Some(Z)
        ));
    }
}

#[cfg(test)]
mod bypass_from_settings_tests {
    use super::join_bypass;

    #[test]
    fn local_first_then_custom_without_repeats() {
        let custom = vec![
            "Example.com".to_owned(),
            " localhost ".to_owned(),
            String::new(),
        ];
        assert_eq!(
            join_bypass(&["localhost", "10.*"], &custom, true, ";"),
            "localhost;10.*;Example.com"
        );
    }

    #[test]
    fn local_off_keeps_only_custom() {
        let custom = vec!["a.test".to_owned(), "A.TEST".to_owned()];
        assert_eq!(join_bypass(&["localhost"], &custom, false, ","), "a.test");
        assert_eq!(join_bypass(&["localhost"], &[], false, ","), "");
    }

    #[test]
    fn proxy_endpoint_matching_distinguishes_zephyr_from_other_apps() {
        assert!(super::proxy_endpoints_match(
            "http://127.0.0.1:7890",
            "127.0.0.1:7890"
        ));
        assert!(super::proxy_endpoints_match(
            "127.0.0.1:7890",
            "127.0.0.1:7890\n"
        ));
        assert!(super::proxy_endpoints_match(
            "http=127.0.0.1:7890;https=127.0.0.1:7890",
            "127.0.0.1:7890"
        ));
        // Mixed per-protocol configuration partly owned by another app must be rejected.
        assert!(!super::proxy_endpoints_match(
            "http=127.0.0.1:1080;https=127.0.0.1:7890",
            "127.0.0.1:7890"
        ));
        // Bracketed and unbracketed IPv6 endpoints must match when host & port agree.
        assert!(super::proxy_endpoints_match(
            "http://::1:7890",
            "[::1]:7890"
        ));
        assert!(!super::proxy_endpoints_match(
            "http://::1:1080",
            "[::1]:7890"
        ));
        assert!(!super::proxy_endpoints_match(
            "http://127.0.0.1:1080",
            "127.0.0.1:7890"
        ));
        assert!(!super::proxy_endpoints_match("", "127.0.0.1:7890"));
        assert!(super::proxy_endpoints_match(
            "socks://127.0.0.1:7890",
            "127.0.0.1:7890"
        ));
        assert!(super::proxy_endpoints_match(
            "socks5://[::1]:7890",
            "[::1]:7890"
        ));
    }

    #[test]
    fn all_active_endpoints_owned_rejects_mixed_or_empty_endpoints() {
        assert!(!super::all_active_endpoints_owned(&[], "127.0.0.1:7890"));
        assert!(super::all_active_endpoints_owned(
            &[
                "http://127.0.0.1:7890".to_owned(),
                "https://127.0.0.1:7890".to_owned(),
                "socks://127.0.0.1:7890".to_owned(),
            ],
            "127.0.0.1:7890"
        ));
        // HTTP is Zephyr's, but HTTPS/SOCKS or another service belongs to another app.
        assert!(!super::all_active_endpoints_owned(
            &[
                "http://127.0.0.1:7890".to_owned(),
                "https://127.0.0.1:1080".to_owned(),
            ],
            "127.0.0.1:7890"
        ));
        // An enabled service with an empty endpoint must also fail ownership.
        assert!(!super::all_active_endpoints_owned(
            &["http://127.0.0.1:7890".to_owned(), String::new()],
            "127.0.0.1:7890"
        ));
    }

    #[test]
    fn parse_macos_proxy_endpoint_handles_ipv6_and_disabled() {
        let ipv6 = "Enabled: Yes\nServer: ::1\nPort: 7890\nAuthenticated Proxy Enabled: 0\n";
        assert_eq!(
            super::parse_macos_proxy_endpoint(ipv6).as_deref(),
            Some("::1:7890")
        );
        let disabled = "Enabled: No\nServer: 127.0.0.1\nPort: 7890\n";
        assert_eq!(super::parse_macos_proxy_endpoint(disabled), None);
        let malformed = "Enabled: Yes\nServer: \nPort: 0\n";
        assert_eq!(
            super::parse_macos_proxy_endpoint(malformed).as_deref(),
            Some("")
        );
    }

    #[test]
    fn format_http_proxy_url_brackets_bare_ipv6_only() {
        assert_eq!(
            super::format_http_proxy_url("::1", "7890"),
            "http://[::1]:7890"
        );
        assert_eq!(
            super::format_http_proxy_url("[::1]", "7890"),
            "http://[::1]:7890"
        );
        assert_eq!(
            super::format_http_proxy_url("127.0.0.1", "7890"),
            "http://127.0.0.1:7890"
        );
    }

    #[test]
    fn join_bypass_drops_malformed_entries_with_separators_or_escapes() {
        let custom = vec![
            "intranet.example".to_owned(),
            "bad,entry".to_owned(),
            "bad;entry".to_owned(),
            "bad\\entry".to_owned(),
            "bad'entry".to_owned(),
            "*.corp.local".to_owned(),
        ];
        assert_eq!(
            join_bypass(&["localhost"], &custom, true, ","),
            "localhost,intranet.example,*.corp.local"
        );
    }
}
