//! Script Engine — IPC commands (sandbox, limits, permissions).

#![allow(clippy::needless_pass_by_value)]

use tauri::State;

use clash_prism_script::{SandboxConfig, ScriptContext, ScriptRuntime};

use crate::prism::pipeline::{execute_write_pipeline, pipeline_result_to_json};
use crate::prism::types::{check_input_size, validate_plugin_id};
use crate::prism::PrismState;

/// Execute a JavaScript script inside the Prism sandbox.
///
/// The script receives the running Mihomo configuration as context and can
/// read (but not modify) proxy/state data. Resource limits (execution time,
/// memory, string length, loop iterations, recursion depth) are enforced by
/// the `ScriptLimits` configuration.
///
/// Rate-limited: 10 calls per 10 seconds.
#[tauri::command]
pub fn script_execute(
    state: State<PrismState>,
    script: String,
    script_name: String,
) -> Result<serde_json::Value, String> {
    state.check_rate_limit("script_execute")?;
    // Security: Validate script input size to prevent DoS
    check_input_size(&script, "Script")?;
    let config_str = state.with_ext(|_ext| {
        // Read running config directly from disk
        let paths = crate::ensure_app_storage(&state.app)?;
        std::fs::read_to_string(paths.core_dir.join("run_config.yaml"))
            .map_err(|e| format!("Failed to read running config: {e}"))
    })?;
    let config: serde_json::Value = serde_yaml::from_str(&config_str)
        .unwrap_or_else(|_| serde_json::Value::Object(serde_json::Map::new()));

    let ctx = ScriptContext {
        core_type: "mihomo".to_owned(),
        core_version: String::new(),
        platform: std::env::consts::OS.to_owned(),
        profile_name: String::new(),
    };

    let runtime = ScriptRuntime::with_context(ctx);
    let result = runtime.execute(&script, &script_name, &config);

    // ScriptResult fields don't all implement Serialize; convert manually
    let logs: Vec<serde_json::Value> = result
        .logs
        .iter()
        .map(|l| {
            serde_json::json!({
                "level": format!("{:?}", l.level),
                "message": l.message,
            })
        })
        .collect();
    let value = serde_json::json!({
        "success": result.success,
        "error": result.error,
        "duration_us": result.duration_us,
        "logs": logs,
    });
    Ok(value)
}

/// Execute a JavaScript override script inside the Prism sandbox.
///
/// The script receives the running Mihomo configuration as context and can
/// **modify** it via `main(config)`. The modified config is written back to
/// `run_config.yaml` and hot-reloaded via the Mihomo REST API.
///
/// Rate-limited: 5 calls per 10 seconds.
///
/// The synchronous script, write and reload run together on a blocking worker.
#[tauri::command]
pub async fn script_execute_write(
    state: State<'_, PrismState>,
    script: String,
    script_name: String,
) -> Result<serde_json::Value, String> {
    state.check_rate_limit("script_execute_write")?;
    // Security: Validate script input size to prevent DoS
    check_input_size(&script, "Script")?;

    let app = state.app.clone();
    tokio::task::spawn_blocking(move || {
        let state = tauri::Manager::state::<PrismState>(&app);
        let result = execute_write_pipeline(&state, &script, &script_name)?;
        Ok(pipeline_result_to_json(&result))
    })
    .await
    .map_err(|error| format!("Script write task failed: {error}"))?
}

#[tauri::command]
pub fn script_validate(script: String) -> Result<bool, String> {
    check_input_size(&script, "Script")?;
    let runtime = ScriptRuntime::new();
    match runtime.validate(&script) {
        Ok(()) => Ok(true),
        Err(_) => Ok(false), // Validation returns error message, script is unsafe
    }
}

/// Get the current sandbox configuration.
#[tauri::command]
pub fn script_get_sandbox(state: State<PrismState>) -> Result<serde_json::Value, String> {
    let (an, af, ac, aw) = {
        let lock = state.lock_inner()?;
        let sb = &lock.sandbox_config;
        let result = (
            sb.allow_network,
            sb.allow_filesystem,
            sb.allow_child_process,
            sb.allow_workers,
        );
        drop(lock);
        result
    };
    Ok(serde_json::json!({
        "allowNetwork": an,
        "allowFilesystem": af,
        "allowChildProcess": ac,
        "allowWorkers": aw,
    }))
}

/// Minimum and maximum bounds for script limits (defense-in-depth against resource exhaustion and misconfiguration).
pub const MIN_EXECUTION_TIME_MS: u64 = 100;
pub const MAX_EXECUTION_TIME_MS: u64 = 300_000; // 5 minutes
pub const MIN_MEMORY_BYTES: usize = 1024 * 1024; // 1 MB
pub const MAX_MEMORY_BYTES: usize = 512 * 1024 * 1024; // 512 MB
pub const MIN_LOOP_ITERATIONS: u64 = 1_000;
pub const MAX_LOOP_ITERATIONS: u64 = 10_000_000;
pub const MIN_RECURSION_DEPTH: u32 = 8;
pub const MAX_RECURSION_DEPTH: u32 = 512;

/// Set the sandbox configuration.
///
/// These flags never give scripts any capability: the `QuickJS` runtime has
/// no network, filesystem, child-process or worker API at all. In
/// clash-prism-script a `true` flag only skips the static pre-check that
/// rejects scripts mentioning such APIs early with a clear error, and Zephyr
/// runs every script with the strict pre-check regardless of these flags.
/// The command is kept so existing callers keep working, and the change is
/// logged as plain information rather than as a privilege grant.
#[tauri::command]
pub fn script_set_sandbox(
    state: State<PrismState>,
    allow_network: bool,
    allow_filesystem: bool,
    allow_child_process: bool,
    allow_workers: bool,
) -> Result<(), String> {
    let mut lock = state.lock_inner()?;
    lock.sandbox_config.allow_network = allow_network;
    lock.sandbox_config.allow_filesystem = allow_filesystem;
    lock.sandbox_config.allow_child_process = allow_child_process;
    lock.sandbox_config.allow_workers = allow_workers;
    drop(lock);

    let message = sandbox_flags_log_message(
        allow_network,
        allow_filesystem,
        allow_child_process,
        allow_workers,
    );
    emit_info!(Prism, PRISM_SANDBOX_CHANGED, "{message}");
    Ok(())
}

/// Log line for a sandbox flag change. It states what the flags really are
/// (static pre-check switches) so the log never reads as a privilege grant.
pub(crate) fn sandbox_flags_log_message(
    allow_network: bool,
    allow_filesystem: bool,
    allow_child_process: bool,
    allow_workers: bool,
) -> String {
    format!(
        "Script sandbox pre-check flags updated: skip_network_check={allow_network}, \
         skip_filesystem_check={allow_filesystem}, skip_child_process_check={allow_child_process}, \
         skip_workers_check={allow_workers}. These flags grant no capability: the script runtime \
         has no network, filesystem, child-process or worker API, and Zephyr runs scripts with \
         the strict pre-check."
    )
}

/// Get the current script resource limits.
#[tauri::command]
pub fn script_get_limits(state: State<PrismState>) -> Result<serde_json::Value, String> {
    let (et, mm, os, le, ss, sc, sl, mi, mr) = {
        let lock = state.lock_inner()?;
        let l = &lock.script_limits;
        let result = (
            l.max_execution_time_ms,
            l.max_memory_bytes,
            l.max_output_size_bytes,
            l.max_log_entries,
            l.max_script_size_bytes,
            l.max_config_bytes,
            l.max_string_length,
            l.max_loop_iterations,
            l.max_recursion_depth,
        );
        drop(lock);
        result
    };
    Ok(serde_json::json!({
        "maxExecutionTimeMs": et,
        "maxMemoryBytes": mm,
        "maxOutputSizeBytes": os,
        "maxLogEntries": le,
        "maxScriptSizeBytes": ss,
        "maxConfigBytes": sc,
        "maxStringLength": sl,
        "maxLoopIterations": mi,
        "maxRecursionDepth": mr,
    }))
}

/// Validate script limits boundaries.
pub(crate) fn validate_script_limits(
    max_execution_time_ms: Option<u64>,
    max_memory_bytes: Option<usize>,
    max_loop_iterations: Option<u64>,
    max_recursion_depth: Option<u32>,
) -> Result<(), String> {
    if let Some(v) = max_execution_time_ms {
        if !(MIN_EXECUTION_TIME_MS..=MAX_EXECUTION_TIME_MS).contains(&v) {
            return Err(format!(
                "max_execution_time_ms must be between {MIN_EXECUTION_TIME_MS}ms and {MAX_EXECUTION_TIME_MS}ms (got {v})"
            ));
        }
    }
    if let Some(v) = max_memory_bytes {
        if !(MIN_MEMORY_BYTES..=MAX_MEMORY_BYTES).contains(&v) {
            return Err(format!(
                "max_memory_bytes must be between {MIN_MEMORY_BYTES} bytes (1MB) and {MAX_MEMORY_BYTES} bytes (512MB) (got {v})"
            ));
        }
    }
    if let Some(v) = max_loop_iterations {
        if !(MIN_LOOP_ITERATIONS..=MAX_LOOP_ITERATIONS).contains(&v) {
            return Err(format!(
                "max_loop_iterations must be between {MIN_LOOP_ITERATIONS} and {MAX_LOOP_ITERATIONS} (got {v})"
            ));
        }
    }
    if let Some(v) = max_recursion_depth {
        if !(MIN_RECURSION_DEPTH..=MAX_RECURSION_DEPTH).contains(&v) {
            return Err(format!(
                "max_recursion_depth must be between {MIN_RECURSION_DEPTH} and {MAX_RECURSION_DEPTH} (got {v})"
            ));
        }
    }
    Ok(())
}

/// Set the script resource limits with strict boundary validation.
#[tauri::command]
pub fn script_set_limits(
    state: State<PrismState>,
    max_execution_time_ms: Option<u64>,
    max_memory_bytes: Option<usize>,
    max_loop_iterations: Option<u64>,
    max_recursion_depth: Option<u32>,
) -> Result<(), String> {
    validate_script_limits(
        max_execution_time_ms,
        max_memory_bytes,
        max_loop_iterations,
        max_recursion_depth,
    )?;

    let mut lock = state.lock_inner()?;
    if let Some(v) = max_execution_time_ms {
        lock.script_limits.max_execution_time_ms = v;
    }
    if let Some(v) = max_memory_bytes {
        lock.script_limits.max_memory_bytes = v;
    }
    if let Some(v) = max_loop_iterations {
        lock.script_limits.max_loop_iterations = v;
    }
    if let Some(v) = max_recursion_depth {
        lock.script_limits.max_recursion_depth = v;
    }
    drop(lock);
    Ok(())
}

/// Record per-plugin sandbox flags.
///
/// Like the global flags, these are bookkeeping only: the script runtime
/// never reads them and they give the plugin no network or filesystem access.
#[tauri::command]
pub fn script_grant_plugin(
    state: State<PrismState>,
    plugin_id: String,
    allow_network: bool,
    allow_filesystem: bool,
) -> Result<(), String> {
    validate_plugin_id(&plugin_id)?;
    let mut lock = state.lock_inner()?;
    let mut plugin_config = SandboxConfig::strict();
    plugin_config.allow_network = allow_network;
    plugin_config.allow_filesystem = allow_filesystem;
    lock.sandbox_config.grant(&plugin_id, plugin_config);
    drop(lock);
    Ok(())
}

/// Revoke sandbox permissions for a specific plugin.
#[tauri::command]
pub fn script_revoke_plugin(state: State<PrismState>, plugin_id: String) -> Result<(), String> {
    validate_plugin_id(&plugin_id)?;
    let mut lock = state.lock_inner()?;
    lock.sandbox_config.revoke(&plugin_id);
    drop(lock);
    Ok(())
}

/// Check if a plugin has a specific sandbox permission.
#[tauri::command]
pub fn script_check_plugin_permission(
    state: State<PrismState>,
    plugin_id: String,
    permission: String,
) -> Result<bool, String> {
    validate_plugin_id(&plugin_id)?;
    let lock = state.lock_inner()?;
    let sp = match permission.as_str() {
        "network" => clash_prism_script::sandbox::SandboxPermission::Network,
        "filesystem" => clash_prism_script::sandbox::SandboxPermission::Filesystem,
        "child_process" => clash_prism_script::sandbox::SandboxPermission::ChildProcess,
        "workers" => clash_prism_script::sandbox::SandboxPermission::Workers,
        _ => return Err(format!("Unknown sandbox permission: {permission}")),
    };
    Ok(lock.sandbox_config.is_plugin_permitted(&plugin_id, sp))
}

/// Whether every sandbox pre-check flag is still at its strict default.
/// `false` means only that some static pre-check would be skipped; scripts
/// still have no network, filesystem, child-process or worker API.
#[tauri::command]
pub fn script_is_sandbox_safe(state: State<PrismState>) -> Result<bool, String> {
    let lock = state.lock_inner()?;
    Ok(lock.sandbox_config.is_safe())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_validate_script_limits_valid() {
        assert!(validate_script_limits(Some(5000), Some(52428800), Some(100000), Some(32)).is_ok());
        assert!(validate_script_limits(Some(MIN_EXECUTION_TIME_MS), None, None, None).is_ok());
        assert!(validate_script_limits(Some(MAX_EXECUTION_TIME_MS), None, None, None).is_ok());
        assert!(validate_script_limits(None, Some(MIN_MEMORY_BYTES), None, None).is_ok());
        assert!(validate_script_limits(None, Some(MAX_MEMORY_BYTES), None, None).is_ok());
        assert!(validate_script_limits(None, None, Some(MIN_LOOP_ITERATIONS), None).is_ok());
        assert!(validate_script_limits(None, None, Some(MAX_LOOP_ITERATIONS), None).is_ok());
        assert!(validate_script_limits(None, None, None, Some(MIN_RECURSION_DEPTH)).is_ok());
        assert!(validate_script_limits(None, None, None, Some(MAX_RECURSION_DEPTH)).is_ok());
    }

    #[test]
    fn test_validate_script_limits_zero_or_underflow() {
        assert!(validate_script_limits(Some(0), None, None, None).is_err());
        assert!(validate_script_limits(Some(99), None, None, None).is_err());
        assert!(validate_script_limits(None, Some(0), None, None).is_err());
        assert!(validate_script_limits(None, Some(1024 * 1024 - 1), None, None).is_err());
        assert!(validate_script_limits(None, None, Some(0), None).is_err());
        assert!(validate_script_limits(None, None, Some(999), None).is_err());
        assert!(validate_script_limits(None, None, None, Some(0)).is_err());
        assert!(validate_script_limits(None, None, None, Some(7)).is_err());
    }

    #[test]
    fn test_validate_script_limits_overflow() {
        assert!(validate_script_limits(Some(MAX_EXECUTION_TIME_MS + 1), None, None, None).is_err());
        assert!(validate_script_limits(None, Some(MAX_MEMORY_BYTES + 1), None, None).is_err());
        assert!(validate_script_limits(None, None, Some(MAX_LOOP_ITERATIONS + 1), None).is_err());
        assert!(validate_script_limits(None, None, None, Some(MAX_RECURSION_DEPTH + 1)).is_err());
    }

    #[test]
    fn test_script_plugin_validation() {
        let invalid_ids = [
            "../etc/passwd",
            "plugin:stream",
            "plugin\r\n",
            "CON",
            "nul",
            "C:",
            "plugin. ",
            ".CON",
        ];
        for id in invalid_ids {
            assert!(
                validate_plugin_id(id).is_err(),
                "Expected plugin ID '{id}' to be rejected"
            );
        }
        assert!(validate_plugin_id("valid-plugin-id").is_ok());
    }

    #[test]
    fn sandbox_flag_log_does_not_read_as_a_privilege_grant() {
        let message = sandbox_flags_log_message(true, true, true, true);
        assert!(!message.contains("SECURITY WARNING"), "{message}");
        assert!(!message.contains("granted:"), "{message}");
        assert!(message.contains("grant no capability"), "{message}");
        assert!(message.contains("skip_filesystem_check=true"), "{message}");
        assert!(
            message.contains("skip_child_process_check=true"),
            "{message}"
        );
    }

    /// The honest wording rests on this: with every flag on, the runtime
    /// still has no network, filesystem, child-process or worker API. Each
    /// probe gets past the static pre-check (`require` is assembled at run
    /// time, since the pre-check rejects the word itself whatever the flags)
    /// and fails in the runtime: the name is not defined there, or the
    /// runtime hardening disables it.
    #[test]
    fn relaxed_sandbox_flags_grant_scripts_no_runtime_capability() {
        let relaxed = SandboxConfig {
            allow_network: true,
            allow_filesystem: true,
            allow_child_process: true,
            allow_workers: true,
            ..SandboxConfig::strict()
        };
        let runtime = ScriptRuntime::new().sandbox(relaxed);
        let config = serde_json::json!({});
        // The runtime does run scripts: the failures below are its own.
        let control = runtime.execute("const two = 1 + 1;", "relaxed-flags", &config);
        assert!(control.success, "{:?}", control.error);
        for script in [
            "fetch('https://example.com');",
            "new XMLHttpRequest();",
            "new WebSocket('wss://example.com');",
            "new Worker('x.js');",
            "globalThis[['req', 'uire'].join('')]('fs');",
            "globalThis[['req', 'uire'].join('')]('child_process');",
            "std.loadFile('/etc/hosts');",
            "os.exec(['whoami']);",
            "process.exit(0);",
        ] {
            let result = runtime.execute(script, "relaxed-flags", &config);
            assert!(!result.success, "{script} must fail");
            let error = result.error.unwrap_or_default();
            assert!(
                !error.contains("脚本安全验证失败") && !error.contains("沙箱安全检查失败"),
                "{script} must get past the pre-check and fail at run time: {error}"
            );
            assert!(
                error.starts_with("ReferenceError") || error.contains("is disabled"),
                "{script} must find no such API at run time: {error}"
            );
        }
    }

    /// Zephyr's runtimes are built without a sandbox override, so they keep
    /// the strict pre-check whatever `script_set_sandbox` recorded.
    #[test]
    fn zephyr_script_runtime_keeps_strict_precheck() {
        let runtime = ScriptRuntime::with_context(ScriptContext {
            core_type: "mihomo".to_owned(),
            core_version: String::new(),
            platform: std::env::consts::OS.to_owned(),
            profile_name: String::new(),
        });
        assert!(runtime.sandbox_config().is_safe());
        let result = runtime.execute(
            "fetch('https://example.com');",
            "strict",
            &serde_json::json!({}),
        );
        assert!(!result.success);
        // Failing in the runtime would pass too (fetch is not defined there):
        // the strict pre-check is what must reject it.
        let error = result.error.unwrap_or_default();
        assert!(
            error.contains("沙箱安全检查失败") && error.contains("网络访问被沙箱禁止"),
            "the strict pre-check must reject the script: {error}"
        );
    }
}
