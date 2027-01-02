/**
 * @fileoverview Single source of truth for Tauri IPC command names.
 *
 * All invoke() calls in the desktop app MUST reference COMMANDS from this
 * file. When a Rust command is renamed, updating this constant causes
 * TypeScript to flag every call site that needs updating.
 *
 * This is the foundation for future tauri-specta integration (Phase 2),
 * at which point this file will be auto-generated.
 */

// ---------------------------------------------------------------------------
// Core commands
// ---------------------------------------------------------------------------

export const CORE = Object.freeze({
    START_CORE: "start_core",
    GET_KERNEL_INFO: "get_kernel_info",
    RELEASE_DISCONNECT_REQUIREMENT: "release_disconnect_requirement",
    RESTORE_DISCONNECT_PROTECTION: "restore_disconnect_protection",
    ACCEPT_ORDINARY_START: "accept_ordinary_start",
    SET_KERNEL_PREFERENCE: "set_kernel_preference",
    GET_KERNEL_SESSION: "get_kernel_session",
    KERNEL_BALANCER: "kernel_balancer",
    KERNEL_REFRESH: "kernel_refresh",
    KERNEL_DIAGNOSTICS: "kernel_diagnostics",
    ANALYZE_PROFILE_KERNELS: "analyze_profile_kernels",
    LIST_KERNELS: "list_kernels",
    CHECK_KERNEL_UPDATE: "check_kernel_update",
    INSTALL_KERNEL: "install_kernel",
    UNINSTALL_KERNEL: "uninstall_kernel",
    CANCEL_KERNEL_INSTALL: "cancel_kernel_install",
    PREVIEW_NATIVE_KERNEL: "preview_native_kernel",
    PREFLIGHT_KERNEL: "preflight_kernel",
    SWITCH_KERNEL: "switch_kernel",
    UNDO_KERNEL_SWITCH: "undo_kernel_switch",
    ACTIVATE_KERNEL_PROFILE: "activate_kernel_profile",
    SWITCH_BUNDLED_TUN: "switch_bundled_tun",
    RESET_HOSTED_TUN: "reset_hosted_tun",
    PREFLIGHT_NATIVE_KERNEL: "preflight_native_kernel",
    ACTIVATE_NATIVE_KERNEL: "activate_native_kernel",
    CANCEL_KERNEL_PREFLIGHT: "cancel_kernel_preflight",
    PROBE_KERNEL: "probe_kernel",
    STOP_CORE: "stop_core",
    GET_CORE_VERSION: "get_core_version",
    GET_CORE_UPTIME: "get_core_uptime",
    GET_CORE_INSTANCE_REVISION: "get_core_instance_revision",
    READ_CONFIG: "read_config",
    UPDATE_CONFIG: "update_config",
    APPLY_RUNTIME_DNS: "apply_runtime_dns",
    RUNTIME_DNS_READY: "runtime_dns_ready",
    READ_CONFIRMED_TUNNELS: "read_confirmed_tunnels",
    READ_LOG: "read_core_log",
});

// ---------------------------------------------------------------------------
// Config file management
// ---------------------------------------------------------------------------

export const CONFIG_FILES = Object.freeze({
    LIST_CONFIGS: "list_configs",
    UPDATE_CONFIG_URL: "update_config_url",
    UPDATE_SUBSCRIPTION_INTERVAL: "update_subscription_interval",
    UPDATE_SUBSCRIPTION_UA: "update_subscription_ua",
    UPDATE_SUBSCRIPTION_PRIVATE_NETWORK: "update_subscription_private_network",
    UPDATE_SUBSCRIPTION_FETCH_AS: "update_subscription_fetch_as",
    UPDATE_PROXY_SELECTION: "update_proxy_selection",
    UPDATE_PRIMARY_GROUP_PREFERENCE: "update_primary_group_preference",
    UPDATE_SUBSCRIPTION_USER_AGENT: "update_subscription_user_agent",
    UPDATE_LAST_CONFIG: "update_last_config",
    DELETE_CONFIG: "delete_config",
    RENAME_CONFIG: "rename_config",
    READ_CONFIG_FILE: "read_config_file",
    WRITE_CONFIG_FILE: "write_config_file",
    OPEN_FOLDER: "open_config_folder",
    OPEN_LOG_FOLDER: "open_log_folder",
    EXPORT_LOGS: "export_logs",
});

// ---------------------------------------------------------------------------
// System proxy
// ---------------------------------------------------------------------------

export const SYS_PROXY = Object.freeze({
    ENABLE_SYSPROXY: "enable_sysproxy",
    DISABLE_SYSPROXY: "disable_sysproxy",
    GET_SYS_PROXY: "get_sys_proxy",
    HAS_SYSPROXY_OWNERSHIP: "has_sysproxy_ownership",
    IS_SYSPROXY_OWNED_ACTIVE: "is_sysproxy_owned_active",
    RESTORE_SYS_PROXY: "restore_sys_proxy",
});

// ---------------------------------------------------------------------------
// Crypto
// ---------------------------------------------------------------------------

export const CRYPTO = Object.freeze({
    IS_MACHINE_KEY_PERSISTED: "is_machine_key_persisted",
});

// ---------------------------------------------------------------------------
// TUN
// ---------------------------------------------------------------------------

const tunCommands = {
    SET_TUN_ENABLED: "set_tun_enabled",
    APPLY_RUNTIME_TUN: "apply_runtime_tun",
    // Live mode and node owners. `patch_settings` rejects a non-null `mode`, so
    // these are the only way to change either.
    SWITCH_MODE: "switch_mode",
    SWITCH_GLOBAL_NODE: "switch_global_node",
    SWITCH_PROXY_NODE: "switch_proxy_node",
    // Records the TUN preference only, for flows that have already applied TUN
    // to the running core themselves (privileged macOS restart, non-macOS config
    // patch, Linux permission-gated restart, failure rollback).
    RECORD_TUN_ENABLED: "record_tun_enabled",
    CLAIM_TRAY_TUN: "claim_tray_tun",
    RELEASE_TUN_TOGGLE: "release_tun_toggle",
    RESTART_AS_ROOT: "restart_core_as_root_cmd",
    KILL_ALL_AS_ROOT: "kill_all_mihomo_as_root_cmd",
    DISABLE_CMD: "disable_tun_cmd",
    GRANT_LINUX_PERMISSION: "grant_linux_tun_permission",
    GET_TUN_SERVICE_STATUS: "get_tun_service_status",
    INSTALL_TUN_SERVICE: "install_tun_service",
    UNINSTALL_TUN_SERVICE: "uninstall_tun_service",
    // Desktop token only. A service-owned device has independent evidence.
    IS_PROCESS_ELEVATED: "is_process_elevated",
    APPLY_WINDOWS_TCP_OPTIMIZATIONS: "apply_windows_tcp_optimizations",
};
Object.defineProperty(tunCommands, "KILL_ALL_KERNELS_AS_ROOT", {
    value: tunCommands.KILL_ALL_AS_ROOT,
    enumerable: false,
});
export const TUN = Object.freeze(tunCommands);

// ---------------------------------------------------------------------------
// Tray
// ---------------------------------------------------------------------------

export const TRAY = Object.freeze({
    CHANGE_TRAY_ICON: "change_tray_icon",
    GET_TRAY_MENU_STATE: "get_tray_menu_state",
    SET_TRAY_MENU_STATE: "set_tray_menu_state",
    UPDATE_TRAY_FULL_MENU: "update_tray_full_menu",
    UPDATE_TRAY_TOGGLE_STATES: "update_tray_toggle_states",
    GET_TRAY_STATUS: "get_tray_status",
    GET_TRAY_PROXY_STATUS: "get_tray_proxy_status",
    GET_TRAY_ICON_MODE: "get_tray_icon_mode",
});

// ---------------------------------------------------------------------------
// Updater
// ---------------------------------------------------------------------------

export const UPDATER = Object.freeze({
    GET_LATEST_VERSION: "get_latest_version",
    UPDATE_CORE: "update_core",
    UPDATE_GEO_DATA: "update_geo_data",
    GET_LATEST_CLIENT_VERSION: "get_latest_client_version",
    UPDATE_CLIENT: "update_client",
    END_UPDATE_HOLD: "end_update_hold",
    SET_PAGE_BUSY: "set_page_busy",
    GET_LATEST_CLIENT_VERSIONS: "get_latest_client_versions",
});

// ---------------------------------------------------------------------------
// Global shortcuts (rate-limited wrappers)
// ---------------------------------------------------------------------------

export const SHORTCUTS = Object.freeze({
    REGISTER_SHORTCUT: "rate_limited_register_shortcut",
    UNREGISTER_SHORTCUT: "rate_limited_unregister_shortcut",
});

// ---------------------------------------------------------------------------
// Scheduler
// ---------------------------------------------------------------------------

export const SCHEDULER = Object.freeze({
    GET_STATUS: "get_scheduler_status",
    TRIGGER_UPDATE: "trigger_auto_update",
});

// ---------------------------------------------------------------------------
// Settings
// ---------------------------------------------------------------------------

export const SETTINGS = Object.freeze({
    GET_SETTINGS: "get_settings",
    SAVE_SETTINGS: "save_settings",
    PATCH_SETTINGS: "patch_settings",
    FIND_RESERVED_CORE_ARG: "find_reserved_core_arg",
    SET_UI_SCALE: "set_ui_scale",
    GET_THIRD_PARTY_LICENSES: "get_third_party_licenses",
    AUTOSTART_ENABLE: "autostart_enable",
    AUTOSTART_DISABLE: "autostart_disable",
    AUTOSTART_IS_ENABLED: "autostart_is_enabled",
});

// ---------------------------------------------------------------------------
// Misc
// ---------------------------------------------------------------------------

export const MISC = Object.freeze({
    GET_APP_VERSION: "get_app_version",
    GET_PORTABLE_MODE: "get_portable_mode",
    GET_FLATPAK_MODE: "get_flatpak_mode",
    FETCH_NOTICES: "fetch_notices",
    SHOW_MAIN_WINDOW: "show_main_window",
    SEND_NOTIFICATION: "rate_limited_send_notification",
    EXEMPT_UWP_APPS: "exempt_uwp_apps",
    HEARTBEAT: "heartbeat",
    WRITE_FRONTEND_LOG: "write_frontend_log",
    EXPORT_BACKUP: "export_backup",
    IMPORT_BACKUP: "import_backup",
    GET_PROCESS_ICON: "get_process_icon",
    // clash:// links that arrived before the page had its listener.
    TAKE_PENDING_DEEP_LINKS: "take_pending_deep_links",
    // Download speed test through the hidden speed-test listener.
    SPEED_TEST_PORT: "speed_test_port",
    SPEED_TEST_GENERATION: "speed_test_generation",
    SPEED_TEST_READY_GENERATION: "speed_test_ready_generation",
    SPEED_TEST_GROUP_OWNED: "speed_test_group_owned",
    SPEED_TEST_SELECT_NODE: "speed_test_select_node",
    SPEED_TEST_DOWNLOAD: "speed_test_download",
    SPEED_TEST_CANCEL: "speed_test_cancel",
    LOOKUP_EXIT_IP: "lookup_exit_ip",
    LOOKUP_EXIT_IP_CANCEL: "lookup_exit_ip_cancel",
    // AI / streaming availability through the same pinned listener.
    UNLOCK_CHECK: "unlock_check",
    UNLOCK_CHECK_CANCEL: "unlock_check_cancel",
    UNLOCK_CHECK_GENERATION: "unlock_check_generation",
});

// ---------------------------------------------------------------------------
// Subscription
// ---------------------------------------------------------------------------

export const SUBSCRIPTION = Object.freeze({
    DOWNLOAD_SUB: "download_sub",
    DOWNLOAD_SUB_BATCH: "download_sub_batch",
    FETCH_TEXT: "fetch_text",
});

// ---------------------------------------------------------------------------
// Prism Engine
// ---------------------------------------------------------------------------

export const PRISM = Object.freeze({
    APPLY: "prism_apply",
    STATUS: "prism_status",
    LIST_RULES: "prism_list_rules",
    PREVIEW_RULES: "prism_preview_rules",
    GET_LAST_TRACE: "prism_get_last_trace",
    IS_PRISM_RULE: "prism_is_prism_rule",
    INSERT_RULE: "prism_insert_rule",
    INSERT_RULE_AVAILABLE: "prism_insert_rule_available",
    INSERT_RULE_STR: "prism_insert_rule_str",
    TOGGLE_GROUP: "prism_toggle_group",
    TRACE_REPORT: "prism_trace_report",
    TRACE_REPORT_TEXT: "prism_trace_report_text",
    VALIDATE_CONFIG: "prism_validate_config",
    LIST_PROFILES: "prism_list_profiles",
    GET_CORE_INFO: "prism_get_core_info",
    START_WATCHING: "prism_start_watching",
    STOP_WATCHING: "prism_stop_watching",
    IS_WATCHING: "prism_is_watching",
    GET_STATS: "prism_get_stats",
    READ_RAW_PROFILE: "prism_read_raw_profile",
    REBUILD: "prism_rebuild",
});

// ---------------------------------------------------------------------------
// Rule Library (R2)
// ---------------------------------------------------------------------------

export const RULE = Object.freeze({
    // File CRUD
    RULE_LIST: "rule_list",
    RULE_READ: "rule_read",
    RULE_CREATE: "rule_create",
    RULE_UPDATE: "rule_update",
    RULE_DELETE: "rule_delete",
    RULE_RENAME: "rule_rename",
    // Rule extraction
    RULE_EXTRACT_FROM_PROFILE: "rule_extract_from_profile",
    // Rule import
    RULE_IMPORT_TEXT: "rule_import_text",
    RULE_IMPORT_FILE: "rule_import_file",
    RULE_SUBSCRIBE: "rule_subscribe",
    RULE_REFRESH: "rule_refresh",
    RULE_UNSUBSCRIBE: "rule_unsubscribe",
    RULE_SET_INTERVAL: "rule_set_interval",
    RULE_IMPORT_URL: "rule_import_url",
    // Group management
    RULE_GROUP_LIST: "rule_group_list",
    RULE_GROUP_CREATE: "rule_group_create",
    RULE_GROUP_RENAME: "rule_group_rename",
    RULE_GROUP_DELETE: "rule_group_delete",
    RULE_GROUP_MOVE: "rule_group_move",
    // Settings
    RULE_GET_AUTO_APPLY: "rule_get_auto_apply",
    RULE_SET_AUTO_APPLY: "rule_set_auto_apply",
    // Folder
    OPEN_PRISM_FOLDER: "open_prism_folder",
});

// ---------------------------------------------------------------------------
// Plugin System
// ---------------------------------------------------------------------------

export const PLUGIN = Object.freeze({
    DISCOVER: "plugin_discover",
    LOAD: "plugin_load",
    UNLOAD: "plugin_unload",
    ENABLE: "plugin_enable",
    DELETE: "plugin_delete",
    LIST_LOADED: "plugin_list_loaded",
    EXECUTE_HOOK: "plugin_execute_hook",
    LIST_HOOKS: "plugin_list_hooks",
    EXECUTE: "plugin_execute",
    LIST_PERMISSIONS: "plugin_list_permissions",
    CHECK_PERMISSION: "plugin_check_permission",
});

// ---------------------------------------------------------------------------
// Script Engine
// ---------------------------------------------------------------------------

export const SCRIPT = Object.freeze({
    EXECUTE: "script_execute",
    VALIDATE: "script_validate",
    GET_SANDBOX: "script_get_sandbox",
    SET_SANDBOX: "script_set_sandbox",
    GET_LIMITS: "script_get_limits",
    SET_LIMITS: "script_set_limits",
    GRANT_PLUGIN: "script_grant_plugin",
    REVOKE_PLUGIN: "script_revoke_plugin",
    CHECK_PLUGIN_PERMISSION: "script_check_plugin_permission",
    IS_SANDBOX_SAFE: "script_is_sandbox_safe",
});

// ---------------------------------------------------------------------------
// Smart Proxy Selector
// ---------------------------------------------------------------------------

export const SMART = Object.freeze({
    SCORE: "smart_score",
    CONFIG: "smart_config",
    CONFIG_SAVE: "smart_config_save",
    NEXT_INTERVAL: "smart_next_interval",
    RANK: "smart_rank",
    SELECT_BEST: "smart_select_best",
    CLEAR_HISTORY: "smart_clear_history",
    SCORE_AT: "smart_score_at",
    VALIDATE_CONFIG: "smart_validate_config",
    SCHEDULER_CONFIG: "smart_scheduler_config",
    TRIM_HISTORY: "smart_trim_history",
});

// ---------------------------------------------------------------------------
// Failover
// ---------------------------------------------------------------------------

export const FAILOVER = Object.freeze({
    REPORT: "failover_report",
    GET_POLICY: "failover_get_policy",
    SET_POLICY: "failover_set_policy",
    FAILURE_COUNT: "failover_failure_count",
    RESET: "failover_reset",
});

// ---------------------------------------------------------------------------
// KV Store
// ---------------------------------------------------------------------------

export const KV = Object.freeze({
    GET: "kv_get",
    SET: "kv_set",
    DELETE: "kv_delete",
    KEYS: "kv_keys",
});

// ---------------------------------------------------------------------------
// Trace Advanced
// ---------------------------------------------------------------------------

export const TRACE_ADVANCED = Object.freeze({
    STATISTICS: "trace_statistics",
    FILTER_BY_SOURCE: "trace_filter_by_source",
});

// ---------------------------------------------------------------------------
// Override System
// ---------------------------------------------------------------------------

export const OVERRIDE = Object.freeze({
LIST: "override_list",
CREATE: "override_create",
UPDATE: "override_update",
DELETE: "override_delete",
GET_CONTENT: "override_get_content",
SET_CONTENT: "override_set_content",
REORDER: "override_reorder",
TOGGLE: "override_toggle",
TEST: "override_test",
REFRESH_REMOTE: "override_refresh_remote",
APPLY_ALL: "override_apply_all",
EXPORT: "override_export",
IMPORT: "override_import",
});

// ---------------------------------------------------------------------------
// Network Optimization
// ---------------------------------------------------------------------------

export const NETWORK_OPTIM = Object.freeze({
    APPLY_NET_OPTIM: "apply_network_optimizations",
    REVERT_NET_OPTIM: "revert_network_optimizations",
    CHECK_NET_OPTIM_STATUS: "check_network_optimizations_status",
});

// ---------------------------------------------------------------------------
// Network Coordinator
// ---------------------------------------------------------------------------

export const NETWORK_COORDINATOR = Object.freeze({
    GET_NETWORK_STATE: "get_network_state",
    NOTIFY_NETWORK_CHANGE: "notify_network_change",
});

// ---------------------------------------------------------------------------
// Convenience: all command names in one flat object
// ---------------------------------------------------------------------------

export const COMMANDS = Object.freeze({
    ...CORE,
    ...CONFIG_FILES,
    ...SYS_PROXY,
    ...TUN,
    ...TRAY,
    ...UPDATER,
    ...SHORTCUTS,
    ...SCHEDULER,
    ...SETTINGS,
    ...MISC,
    ...CRYPTO,
    ...SUBSCRIPTION,
    ...PRISM,
    ...RULE,
    ...PLUGIN,
    ...SCRIPT,
    ...SMART,
    ...FAILOVER,
    ...KV,
    ...TRACE_ADVANCED,
    ...OVERRIDE,
    ...NETWORK_OPTIM,
    ...NETWORK_COORDINATOR,
    // Preserve namespace access for code that uses COMMANDS.NAMESPACE.X
    CORE, CONFIG_FILES, SYS_PROXY, TUN, TRAY,
    UPDATER, SHORTCUTS, SCHEDULER, SETTINGS, MISC, CRYPTO,
    SUBSCRIPTION, PRISM, RULE, PLUGIN, SCRIPT, SMART,
    FAILOVER, KV, TRACE_ADVANCED, OVERRIDE, NETWORK_OPTIM,
    NETWORK_COORDINATOR,
});
