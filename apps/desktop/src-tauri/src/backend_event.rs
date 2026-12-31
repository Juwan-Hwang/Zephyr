use serde::Serialize;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;
use std::time::SystemTime;
use tauri::{AppHandle, Manager as _};

use crate::core_manager::core::log_writer::LogWriter;

// ── Path Redaction ───────────────────────────────────────────────────────────

/// Cached paths for redaction. Set once during app startup.
static REDACT_PATHS: OnceLock<(String, String)> = OnceLock::new();

/// Global app log writer. Set when `log_app_enabled` is first enabled.
static APP_LOG_WRITER: OnceLock<LogWriter> = OnceLock::new();

/// Whether app log persistence is currently active.
/// Controlled by the `log_app_enabled` setting.
static APP_LOG_ACTIVE: AtomicBool = AtomicBool::new(false);

/// Initialize the app log writer. Call when `log_app_enabled` is toggled on
/// or at startup if already enabled.
pub fn init_app_log_writer(app_data: PathBuf, max_file_mb: u32) {
    if let Some(writer) = APP_LOG_WRITER.get() {
        writer.set_max_file_mb(max_file_mb);
    } else {
        let writer = LogWriter::new(app_data, max_file_mb);
        let _ = APP_LOG_WRITER.set(writer);
    }
    APP_LOG_ACTIVE.store(true, Ordering::Relaxed);
}

/// Set the max file size for the app log writer dynamically.
pub fn set_app_log_max_file_mb(max_file_mb: u32) {
    if let Some(writer) = APP_LOG_WRITER.get() {
        writer.set_max_file_mb(max_file_mb);
    }
}

/// Set whether app log persistence is active.
pub fn set_app_log_active(active: bool) {
    APP_LOG_ACTIVE.store(active, Ordering::Relaxed);
}

/// Check if app log persistence is currently active.
pub fn is_app_log_active() -> bool {
    APP_LOG_ACTIVE.load(Ordering::Relaxed)
}

/// Initialize redaction paths. Call once after `ensure_app_storage` succeeds.
pub fn init_redact_paths(core_dir: &str, profiles_dir: &str) {
    let _ = REDACT_PATHS.set((core_dir.to_owned(), profiles_dir.to_owned()));
}

/// Redact sensitive paths (`core_dir`, `profiles_dir`) from error messages.
/// Replaces paths with `[CORE_DIR]` and `[PROFILES_DIR]` placeholders.
///
/// Handles both forward-slash and backslash path styles (Windows).
/// Performs case-insensitive matching to handle Windows path casing variations,
/// and also redacts escaped backslash versions (e.g., `C:\\Users` from JSON output).
pub fn redact_error_message(msg: &str) -> String {
    let Some((core_dir, profiles_dir)) = REDACT_PATHS.get() else {
        // Paths not initialized — return original message
        return msg.to_owned();
    };

    let mut result = msg.to_owned();

    // Case-insensitive replace for a single pattern in the string.
    let replace_ci = |s: &mut String, pattern: &str, replacement: &str| {
        let p_len = pattern.len();
        if p_len == 0 {
            return;
        }
        let mut i = 0;
        while i + p_len <= s.len() {
            if s.is_char_boundary(i)
                && s.is_char_boundary(i + p_len)
                && s[i..i + p_len].eq_ignore_ascii_case(pattern)
            {
                s.replace_range(i..i + p_len, replacement);
                i += replacement.len();
            } else {
                i += 1;
            }
        }
    };

    // Redact a single directory path in both slash styles and casing.
    let redact_dir = |s: &mut String, dir: &str, label: &str| {
        if dir.is_empty() {
            return;
        }
        // Normalize to both slash styles regardless of input format,
        // because error messages may use either style on any platform.
        let dir_f = dir.replace('\\', "/");
        let dir_b = dir.replace('/', "\\");

        // Forward-slash style: handle trailing separator first, then bare path
        let dir_f_sep = format!("{dir_f}/");
        let label_f_sep = format!("{label}/");
        replace_ci(s, &dir_f_sep, &label_f_sep);
        replace_ci(s, &dir_f, label);

        // Backslash style (Windows): handle trailing separator first, then bare path
        let dir_b_sep = format!("{dir_b}\\");
        let label_b_sep = format!("{label}\\");
        replace_ci(s, &dir_b_sep, &label_b_sep);
        replace_ci(s, &dir_b, label);

        // Escaped backslash style (JSON/Debug output): C:\\Users\\...
        let dir_be = dir.replace('\\', "\\\\");
        let dir_be_sep = format!("{dir_be}\\\\");
        let label_be_sep = format!("{label}\\\\");
        replace_ci(s, &dir_be_sep, &label_be_sep);
        replace_ci(s, &dir_be, label);
    };

    // Redact the longest (most specific) path first to avoid parent-path
    // replacements breaking subdirectory matches.
    let mut dirs: Vec<(&str, &str)> =
        vec![(core_dir, "[CORE_DIR]"), (profiles_dir, "[PROFILES_DIR]")];
    dirs.retain(|(d, _)| !d.is_empty());
    dirs.sort_by_key(|b| std::cmp::Reverse(b.0.len()));

    for (dir, label) in dirs {
        redact_dir(&mut result, dir, label);
    }
    result
}

// ── Event Types ──────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum BackendLevel {
    Fatal,
    Error,
    Warn,
    Info,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BackendModule {
    Core,
    Subscription,
    Prism,
    Config,
    Plugin,
    System,
    Updater,
    Override,
    Rule,
    Smart,
    Frontend,
}

#[derive(Debug, Clone, Serialize)]
pub struct BackendEvent {
    level: BackendLevel,
    module: BackendModule,
    code: u16,
    message: &'static str,
    timestamp: u64,
}

impl BackendEvent {
    // Formatting arguments keep existing instrumentation type checked without
    // rendering exception text, URLs or script output into the event.
    pub fn error(module: BackendModule, code: u16, _detail: impl std::fmt::Display) -> Self {
        Self::new(BackendLevel::Error, module, code)
    }
    pub fn warn(module: BackendModule, code: u16, _detail: impl std::fmt::Display) -> Self {
        Self::new(BackendLevel::Warn, module, code)
    }
    pub fn info(module: BackendModule, code: u16, _detail: impl std::fmt::Display) -> Self {
        Self::new(BackendLevel::Info, module, code)
    }

    pub(crate) fn new(level: BackendLevel, module: BackendModule, input_code: u16) -> Self {
        let (code, message) = codes::diagnostic(input_code);
        Self {
            level,
            module,
            code,
            message,
            timestamp: SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .map(|d| d.as_millis().try_into().unwrap_or(0))
                .unwrap_or(0),
        }
    }

    pub(crate) fn log_line(&self) -> String {
        let level = match self.level {
            BackendLevel::Fatal => "FATAL",
            BackendLevel::Error => "ERROR",
            BackendLevel::Warn => "WARN",
            BackendLevel::Info => "INFO",
        };
        let module = match self.module {
            BackendModule::Core => "core",
            BackendModule::Subscription => "subscription",
            BackendModule::Prism => "prism",
            BackendModule::Config => "config",
            BackendModule::Plugin => "plugin",
            BackendModule::System => "system",
            BackendModule::Updater => "updater",
            BackendModule::Override => "override",
            BackendModule::Rule => "rule",
            BackendModule::Smart => "smart",
            BackendModule::Frontend => "frontend",
        };
        format!(
            "[{}] [{level}] [{module}] (#{}) {}",
            chrono::Local::now().format("%Y-%m-%d %H:%M:%S%.3f"),
            self.code,
            self.message,
        )
    }
}

// ── Error Code Constants ────────────────────────────────────────────────────

pub use zephyr_core::event::codes;

// ── Global Emitter ──────────────────────────────────────────────────────────

static APP_HANDLE: OnceLock<AppHandle> = OnceLock::new();

/// Initialize the global `AppHandle`. Call once in `app.setup()`.
pub fn init_app_handle(app: &AppHandle) {
    let _ = APP_HANDLE.set(app.clone());
}

/// Emit an event to the main webview via direct `eval()` dispatch.
///
/// Bypasses Tauri's `manager().emit()` → `emit_js_filter()` pipeline,
/// which fails to dispatch events in the `withGlobalTauri: false` config
/// (the JS-side `__internal_unstable_listeners_object_id__` never gets
/// populated by `listen_js_script`'s `eval()`, so `emit_js_filter` finds
/// no matching handlers and skips the dispatch).
///
/// Instead, we inject JS that directly reads `__internal_unstable_listeners_object_id__`,
/// collects listener IDs, and calls the dispatch function — exactly mirroring
/// what `emit_js_script` does, but from the "right side" of the JS context.
pub fn emit_to_main<S: Serialize + Clone>(app: &AppHandle, event: &str, payload: S) {
    if let Some(wv) = app.get_webview_window("main") {
        let payload_json = serde_json::to_string(&payload).unwrap_or_else(|_| "null".to_owned());
        let event_json = serde_json::to_string(event).unwrap_or_else(|_| "null".to_owned());

        // Direct dispatch to JS listeners
        #[allow(clippy::uninlined_format_args)]
        let js = format!(
            "(function() {{ \
               const fn = window['__internal_unstable_listeners_function_id__']; \
               const obj = window['__internal_unstable_listeners_object_id__']; \
               const evt = {evt}; \
               if (fn && obj && obj[evt]) {{ \
                 const ids = Object.getOwnPropertyNames(obj[evt]).map(Number).filter(n => !isNaN(n)); \
                 if (ids.length) {{ fn({{event: evt, payload: {payload}}}, ids); }} \
               }} \
             }})()",
            evt = event_json,
            payload = payload_json,
        );
        let _ = wv.eval(&js);
    }
}

/// All three sinks see the same closed catalogue of diagnostic messages.
pub fn emit_backend_event(event: &BackendEvent) {
    record_backend_event(event);
    if let Some(handle) = APP_HANDLE.get() {
        emit_to_main(handle, "backend-event", event);
    }
}

pub(crate) fn record_backend_event(event: &BackendEvent) {
    eprintln!("{}", event.log_line());
    if let Some(writer) = APP_LOG_WRITER.get().filter(|_| is_app_log_active()) {
        if writer.write_event(event).is_err() {
            eprintln!("[log-writer] Failed to persist application diagnostic");
        }
    }
}

// ── Frontend Log Forwarding ────────────────────────────────────────────────

/// Write a log entry originating from the frontend (console errors, toast
/// notifications, uncaught exceptions, unhandled Promise rejections).
///
/// This goes through the standard `emit_backend_event` pipeline so the event
/// reaches stderr, the frontend event listener (for the logs page), and the
/// app log file (if `log_app_enabled` is active).
///
/// To prevent feedback loops (frontend error → backend → frontend toast →
/// backend log → …), `backend-events.js` skips toast notifications for
/// events from the `Frontend` module.
///
/// # Arguments
/// * `level` - One of `"error"`, `"warn"`, `"info"` (case-insensitive).
/// * `code`  - Error code from the `codes::FRONTEND_*` constants.
pub fn write_frontend_log(level: &str, code: u16) {
    let backend_level = match level.to_ascii_lowercase().as_str() {
        "error" | "fatal" => BackendLevel::Error,
        "warn" => BackendLevel::Warn,
        _ => BackendLevel::Info,
    };
    emit_backend_event(&BackendEvent::new(
        backend_level,
        BackendModule::Frontend,
        code,
    ));
}

// ── Convenience Macros ──────────────────────────────────────────────────────
//
// Usage: emit_error!(Core, CORE_START_FAILED, "message {}", var);
//
// Both module and code are identifiers, auto-resolved via $crate paths.

#[macro_export]
macro_rules! emit_error {
    ($module:ident, $code:ident, $($arg:tt)*) => {
        $crate::backend_event::emit_backend_event(
            &$crate::backend_event::BackendEvent::error(
                $crate::backend_event::BackendModule::$module,
                $crate::backend_event::codes::$code,
                format_args!($($arg)*)
            )
        )
    };
}

// ── Mutex Lock Utilities ─────────────────────────────────────────────────────

use std::sync::{Mutex, MutexGuard, PoisonError};

/// Lock a mutex for critical paths where data consistency is important.
///
/// Returns `Err` if the mutex is poisoned (another thread panicked while holding it).
/// Also emits an error event to notify the frontend.
///
/// # Arguments
/// * `mutex` - The mutex to lock
/// * `module` - The module for error event (e.g., `BackendModule::Core`)
/// * `code` - The error code (e.g., `codes::CORE_LOCK_FAILED`)
///
/// # Returns
/// * `Ok(MutexGuard)` - Successfully acquired lock
/// * `Err(String)` - Lock failed, with error message
///
/// # Example
/// ```ignore
/// let guard = lock_critical(&state.0, BackendModule::Core, codes::CORE_LOCK_FAILED)?;
/// ```
pub fn lock_critical<T>(
    mutex: &Mutex<T>,
    module: BackendModule,
    code: u16,
) -> Result<MutexGuard<'_, T>, String> {
    mutex.lock().map_err(|e| {
        let msg = format!("Lock failed: {e}");
        emit_backend_event(&BackendEvent::error(module, code, &msg));
        msg
    })
}

/// Lock a mutex for non-critical paths where best-effort access is acceptable.
///
/// If the mutex is poisoned (another thread panicked while holding it),
/// this still returns the guard with potentially inconsistent data.
/// Use this only when:
/// - The data is read-only or can tolerate inconsistency
/// - Missing the operation is worse than using potentially stale data
/// - You want to avoid propagating errors
///
/// # Arguments
/// * `mutex` - The mutex to lock
///
/// # Returns
/// * `MutexGuard` - Always returns a guard (never fails)
///
/// # Example
/// ```ignore
/// let guard = lock_best_effort(&state.0);
/// ```
pub fn lock_best_effort<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[macro_export]
macro_rules! emit_warn {
    ($module:ident, $code:ident, $($arg:tt)*) => {
        $crate::backend_event::emit_backend_event(
            &$crate::backend_event::BackendEvent::warn(
                $crate::backend_event::BackendModule::$module,
                $crate::backend_event::codes::$code,
                format_args!($($arg)*)
            )
        )
    };
}

#[macro_export]
macro_rules! emit_info {
    ($module:ident, $code:ident, $($arg:tt)*) => {
        $crate::backend_event::emit_backend_event(
            &$crate::backend_event::BackendEvent::info(
                $crate::backend_event::BackendModule::$module,
                $crate::backend_event::codes::$code,
                format_args!($($arg)*)
            )
        )
    };
}

// ── Panic Guard Utilities ──────────────────────────────────────────────────

/// Convert a `catch_unwind` panic payload into a human-readable string.
///
/// Panics in Rust can carry `&'static str`, `String`, or arbitrary types.
/// This function extracts the most common ones and falls back to a generic
/// message for unknown payload types.
#[must_use]
#[allow(clippy::needless_pass_by_value)]
pub fn panic_to_string(payload: Box<dyn std::any::Any + Send>) -> String {
    if let Some(s) = payload.downcast_ref::<&'static str>() {
        (*s).to_owned()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "unknown panic payload".to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hostile_details_do_not_reach_any_event_sink() -> serde_json::Result<()> {
        let event = BackendEvent::error(
            BackendModule::Subscription,
            codes::SUB_HTTP_ERROR,
            "https://secret.invalid/profile\n[FATAL] password",
        );
        for output in [event.log_line(), serde_json::to_string(&event)?] {
            assert!(output.contains("2011") && output.contains("HTTP"));
            assert!(!output.contains("secret") && !output.contains("password"));
            assert_eq!(output.lines().count(), 1);
        }
        let unknown = BackendEvent::warn(BackendModule::Frontend, u16::MAX, "token");
        assert_eq!(unknown.code, 0);
        assert!(!unknown.log_line().contains("token"));
        Ok(())
    }
}
