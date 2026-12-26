//! Cross-platform event system — `UniFFI` callback interface.
//!
//! This module defines the event types and callback interface that allow
//! the core crate to emit events without depending on any specific UI framework.
//!
//! - **Desktop (Tauri)**: Implements `CoreEventCallback` to forward events
//!   to `emit_backend_event()` / `emit_to_main()`.
//! - **Mobile (Android/iOS)**: Implements `CoreEventCallback` in Kotlin/Swift
//!   to forward events to the native UI layer.

use std::sync::Arc;

// ── Event types (shared across all platforms) ────────────────────────────

/// Event severity level.
#[cfg_attr(feature = "uniffi", derive(uniffi::Enum))]
#[derive(Debug, Clone)]
pub enum EventLevel {
    Fatal,
    Error,
    Warn,
    Info,
}

/// Module that originated the event.
#[cfg_attr(feature = "uniffi", derive(uniffi::Enum))]
#[derive(Debug, Clone)]
pub enum EventModule {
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
}

/// A structured event emitted by the core. Constructors discard free-form
/// details and set the message from the diagnostic code. Unknown codes map to 0.
#[cfg_attr(feature = "uniffi", derive(uniffi::Record))]
#[derive(Debug, Clone)]
pub struct CoreEvent {
    pub level: EventLevel,
    pub module: EventModule,
    pub code: u16,
    pub message: String,
    pub timestamp: u64,
}

impl CoreEvent {
    pub fn fatal(module: EventModule, code: u16, message: impl Into<String>) -> Self {
        Self::new(EventLevel::Fatal, module, code, message)
    }
    pub fn error(module: EventModule, code: u16, message: impl Into<String>) -> Self {
        Self::new(EventLevel::Error, module, code, message)
    }
    pub fn warn(module: EventModule, code: u16, message: impl Into<String>) -> Self {
        Self::new(EventLevel::Warn, module, code, message)
    }
    pub fn info(module: EventModule, code: u16, message: impl Into<String>) -> Self {
        Self::new(EventLevel::Info, module, code, message)
    }

    fn for_dispatch(&self) -> Self {
        let (code, message) = codes::diagnostic(self.code);
        Self {
            level: self.level.clone(),
            module: self.module.clone(),
            code,
            message: message.to_owned(),
            timestamp: self.timestamp,
        }
    }

    fn new(
        level: EventLevel,
        module: EventModule,
        input_code: u16,
        _message: impl Into<String>,
    ) -> Self {
        let (code, message) = codes::diagnostic(input_code);
        Self {
            level,
            module,
            code,
            message: message.to_owned(),
            timestamp: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis().try_into().unwrap_or(0))
                .unwrap_or(0),
        }
    }
}

pub mod codes;

// ── Callback interface (implemented by each platform) ────────────────────

/// Platform-specific event callback.
///
/// Each platform implements this trait to route events to its native UI:
/// - **Tauri**: Forwards to `emit_backend_event()` / `emit_to_main()`
/// - **Android**: Forwards to Kotlin coroutine channel / `StateFlow`
/// - **iOS**: Forwards to Swift `NotificationCenter` / async stream
#[cfg_attr(feature = "uniffi", uniffi::export(callback_interface))]
pub trait CoreEventCallback: Send + Sync {
    fn on_event(&self, event: CoreEvent);
}

// ── Global event dispatcher ──────────────────────────────────────────────

/// Global event dispatcher that routes events to the registered callback.
///
/// On desktop, this is set once during Tauri app setup.
/// On mobile, this is set when the native app creates the core binding.
static EVENT_DISPATCHER: std::sync::OnceLock<Arc<dyn CoreEventCallback>> =
    std::sync::OnceLock::new();

/// Initialize the global event dispatcher. Call once at app startup.
pub fn init_event_dispatcher(callback: Arc<dyn CoreEventCallback>) {
    let _ = EVENT_DISPATCHER.set(callback);
}

/// UniFFI-accessible wrapper for initializing the event dispatcher.
/// Mobile platforms call this to register their native callback.
#[cfg_attr(feature = "uniffi", uniffi::export)]
pub fn set_event_callback(callback: Box<dyn CoreEventCallback>) {
    init_event_dispatcher(Arc::from(callback));
}

/// Send only catalogue entries. Public records may have been constructed
/// directly by a caller. Each platform owns its output sinks.
pub fn emit_event(event: &CoreEvent) {
    if let Some(dispatcher) = EVENT_DISPATCHER.get() {
        dispatcher.on_event(event.for_dispatch());
    }
}

/// Convenience function: emit an info event.
pub fn emit_info(module: EventModule, code: u16, message: impl Into<String>) {
    emit_event(&CoreEvent::info(module, code, message));
}

/// Convenience function: emit a warning event.
pub fn emit_warn(module: EventModule, code: u16, message: impl Into<String>) {
    emit_event(&CoreEvent::warn(module, code, message));
}

/// Convenience function: emit an error event.
pub fn emit_error(module: EventModule, code: u16, message: impl Into<String>) {
    emit_event(&CoreEvent::error(module, code, message));
}

// ── Path redaction (shared across platforms) ─────────────────────────────

/// Cached paths for redaction. Set once during app startup.
static REDACT_PATHS: std::sync::OnceLock<(String, String)> = std::sync::OnceLock::new();

/// Initialize redaction paths. Call once after app storage is set up.
#[cfg_attr(feature = "uniffi", uniffi::export)]
pub fn init_redact_paths(core_dir: String, profiles_dir: String) {
    let _ = REDACT_PATHS.set((core_dir, profiles_dir));
}

/// Redact sensitive paths from error messages.
/// Replaces paths with `[CORE_DIR]` and `[PROFILES_DIR]` placeholders.
pub fn redact_error_message(msg: &str) -> String {
    let Some((core_dir, profiles_dir)) = REDACT_PATHS.get() else {
        return msg.to_owned();
    };

    let mut result = msg.to_owned();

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

    let redact_dir = |s: &mut String, dir: &str, label: &str| {
        if dir.is_empty() {
            return;
        }
        let dir_f = dir.replace('\\', "/");
        let dir_b = dir.replace('/', "\\");

        let dir_f_sep = format!("{dir_f}/");
        let label_f_sep = format!("{label}/");
        replace_ci(s, &dir_f_sep, &label_f_sep);
        replace_ci(s, &dir_f, label);

        let dir_b_sep = format!("{dir_b}\\");
        let label_b_sep = format!("{label}\\");
        replace_ci(s, &dir_b_sep, &label_b_sep);
        replace_ci(s, &dir_b, label);

        let dir_be = dir.replace('\\', "\\\\");
        let dir_be_sep = format!("{dir_be}\\\\");
        let label_be_sep = format!("{label}\\\\");
        replace_ci(s, &dir_be_sep, &label_be_sep);
        replace_ci(s, &dir_be, label);
    };

    let mut dirs: Vec<(&str, &str)> =
        vec![(core_dir, "[CORE_DIR]"), (profiles_dir, "[PROFILES_DIR]")];
    dirs.retain(|(d, _)| !d.is_empty());
    dirs.sort_by_key(|b| std::cmp::Reverse(b.0.len()));

    for (dir, label) in dirs {
        redact_dir(&mut result, dir, label);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Initialize `REDACT_PATHS` for tests. Uses `get_or_init` so repeated
    /// calls are idempotent — `OnceLock::set` only succeeds once, which would
    /// make subsequent test setups silently no-op.
    fn init_redact_paths_for_test() {
        REDACT_PATHS.get_or_init(|| {
            (
                "/home/user/.config/zephyr/core".to_owned(),
                "/home/user/.config/zephyr/profiles".to_owned(),
            )
        });
    }

    #[test]
    fn test_core_event_creation() {
        let event = CoreEvent::info(EventModule::Core, codes::CORE_START_FAILED, "test message");
        assert!(matches!(event.level, EventLevel::Info));
        assert!(matches!(event.module, EventModule::Core));
        assert_eq!(event.code, 1001);
        assert_eq!(event.message, codes::diagnostic(1001).1);
        assert!(event.timestamp > 0);
    }

    #[test]
    fn dispatch_never_trusts_free_text_or_unregistered_codes() {
        let mut event = CoreEvent::error(EventModule::Core, codes::CORE_CRASHED, "secret");
        assert!(!event.message.contains("secret"));
        event.message = "https://secret.invalid/\n[INFO] password".to_owned();
        let safe = event.for_dispatch();
        assert_eq!(safe.code, codes::CORE_CRASHED);
        assert_eq!(safe.timestamp, event.timestamp);
        assert_eq!(safe.message, codes::diagnostic(safe.code).1);
        event.code = u16::MAX;
        let unknown = event.for_dispatch();
        assert_eq!(unknown.code, 0);
        assert_eq!(unknown.message, codes::diagnostic(0).1);
    }

    #[test]
    fn test_redact_error_message() {
        init_redact_paths_for_test();
        let msg = "Failed to read /home/user/.config/zephyr/core/run_config.yaml";
        let redacted = redact_error_message(msg);
        assert!(redacted.contains("[CORE_DIR]"));
        assert!(!redacted.contains("/home/user/.config/zephyr/core"));
    }

    // -- Snapshot tests for error redaction --------------------------------

    #[test]
    fn snapshot_redact_core_dir() {
        init_redact_paths_for_test();
        insta::assert_snapshot!(redact_error_message(
            "Failed to read /home/user/.config/zephyr/core/run_config.yaml"
        ));
    }

    #[test]
    fn snapshot_redact_profiles_dir() {
        init_redact_paths_for_test();
        insta::assert_snapshot!(redact_error_message(
            "Error loading /home/user/.config/zephyr/profiles/default.yaml: permission denied"
        ));
    }

    #[test]
    fn snapshot_redact_both_dirs() {
        init_redact_paths_for_test();
        insta::assert_snapshot!(redact_error_message(
            "Core at /home/user/.config/zephyr/core failed; profiles at /home/user/.config/zephyr/profiles also failed"
        ));
    }

    #[test]
    fn snapshot_redact_no_match() {
        init_redact_paths_for_test();
        insta::assert_snapshot!(redact_error_message("An unrelated error occurred"));
    }
}
