use crate::kernel::state::{AcceptedText, AppliedConfig, RunRef};
use crate::kernel::supervisor::ManagedChild;
use serde::Serialize;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32};
use std::sync::Mutex;
use zephyr_kernel::control::{Fact, RuntimeFacts};
use zephyr_kernel::{KernelKind, RenderReport};

// Global TUN mode flag
pub static TUN_MODE_ACTIVE: AtomicBool = AtomicBool::new(false);

/// Serializes core start operations. Only the start holding the guard can
/// release it (by dropping it), so a start that waits too long gives up
/// instead of taking the lock from one that is still running.
///
/// Crate-private: the lock is not reentrant, so code holding it must not
/// call a start entry point: one that waits until the lock is free would
/// wait forever, a bounded one gives up with "already starting".
pub(crate) static CORE_START_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// How long a start waits for an earlier one before giving up. Longer than
/// a config save holds the lock at most (its hot reload may take
/// `config_manager::CONFIG_RELOAD_TIMEOUT`), so a profile switch made while
/// a save reloads waits for it instead of reporting another start.
pub const CORE_START_LOCK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(45);

/// The error a start returns when another start still holds the start lock
/// after [`CORE_START_LOCK_TIMEOUT`].
pub const CORE_ALREADY_STARTING: &str = "core is already starting; please wait and try again";

/// Wait up to `timeout` for `lock`; `None` when it is still held then. The
/// guard is the only way to release the lock, so a start that times out
/// never runs alongside the one still holding it, and the earlier start
/// finishing later cannot release a lock it no longer holds.
pub async fn acquire_start_lock(
    lock: &tokio::sync::Mutex<()>,
    timeout: std::time::Duration,
) -> Option<tokio::sync::MutexGuard<'_, ()>> {
    tokio::time::timeout(timeout, lock.lock()).await.ok()
}

/// How long a start waits for an earlier one still holding the start lock.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StartLockWait {
    /// Give up after [`CORE_START_LOCK_TIMEOUT`]: a start the user asked for
    /// and is waiting on, which reports [`CORE_ALREADY_STARTING`] instead.
    Bounded,
    /// Wait until the earlier start ends, however long it takes: a background
    /// restart that still has to run after it (resume recovery, the restart
    /// onto a core binary the updater just installed).
    UntilFree,
}

/// Take `lock` the way `wait` says; `None` only when a [`StartLockWait::Bounded`]
/// wait ran out.
pub async fn wait_for_start_lock(
    lock: &tokio::sync::Mutex<()>,
    wait: StartLockWait,
) -> Option<tokio::sync::MutexGuard<'_, ()>> {
    match wait {
        StartLockWait::Bounded => acquire_start_lock(lock, CORE_START_LOCK_TIMEOUT).await,
        StartLockWait::UntilFree => Some(lock.lock().await),
    }
}

// Global lock to prevent concurrent TUN toggle operations (from both main UI and tray)
pub static TUN_TOGGLING: AtomicBool = AtomicBool::new(false);

// Global log persistence flags
pub static LOG_CORE_ENABLED: AtomicBool = AtomicBool::new(false);
pub static LOG_MAX_FILE_MB: AtomicU32 = AtomicU32::new(50);

#[cfg(target_os = "windows")]
pub const CREATE_NO_WINDOW: u32 = 0x08000000;

pub use zephyr_kernel::subscription::FetchAs;

pub const MAX_RESPONSE_SIZE: usize = 10 * 1024 * 1024; // 10MB

#[derive(Serialize)]
pub struct ConfigInfo {
    pub name: String,
    #[serde(skip_serializing)]
    pub url: Option<String>,
    pub url_display: Option<String>,
    pub sub_info: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_updated: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auto_update_interval: Option<u64>,
    /// Per-subscription User-Agent override (exposed to frontend for the edit panel).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_agent: Option<String>,
    /// Per-subscription "allow local network addresses" switch (#284), shown in
    /// the edit panel.
    pub allow_private_network: bool,
    /// Explicit kernel family override for this profile, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kernel: Option<zephyr_kernel::KernelKind>,
    pub(crate) effective_kernel: Option<zephyr_kernel::KernelSelection>,
    pub(crate) kernel_source: config_manager::KernelSource,
    pub(crate) kernel_evidence: Option<crate::kernel::prepared::catalog::Report>,
    pub fetch_as: FetchAs,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) graft: Option<subscription::answers::Report>,
    pub metadata_unavailable: bool,
}

pub use zephyr_kernel::control::{ProxyEndpoint, ProxyScheme};

pub mod session;

pub struct CoreData {
    extension: Option<session::ExtensionSession>,
    process: Option<ManagedChild>,
    #[cfg(any(test, target_os = "macos"))]
    privileged: Option<crate::kernel::supervisor::OwnedPid>,
    last_secret: String,
    last_config_path: Option<String>,
    last_custom_args: Option<Vec<String>>,
    last_port: Option<u16>,
    runtime_facts: RuntimeFacts,
    speed_test_listener: Option<crate::speed_test::Listener>,
    speed_test_group_owned: Option<bool>,
    kernel: KernelKind,
    applied: Option<AppliedConfig>,
    runtime_reload_unconfirmed: bool,
    last_log_path: Option<String>,
    /// Monotonic time when mihomo process was spawned (None if not started).
    started_at: Option<std::time::Instant>,
    instance_revision: u64,
}

impl Default for CoreData {
    fn default() -> Self {
        Self::new()
    }
}

impl CoreData {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            extension: None,
            process: None,
            #[cfg(any(test, target_os = "macos"))]
            privileged: None,
            last_secret: String::new(),
            last_config_path: None,
            last_custom_args: None,
            last_port: None,
            runtime_facts: RuntimeFacts::UNKNOWN,
            speed_test_listener: None,
            speed_test_group_owned: None,
            kernel: KernelKind::Mihomo,
            applied: None,
            runtime_reload_unconfirmed: false,
            last_log_path: None,
            started_at: None,
            instance_revision: 0,
        }
    }

    #[must_use]
    pub const fn process(&self) -> Option<&ManagedChild> {
        self.process.as_ref()
    }
    /// Only the privileged launch or verified adoption can bind an owner.
    /// A live receipt read later cannot establish a new owner's authority.
    #[cfg(any(test, target_os = "macos"))]
    pub(crate) const fn privileged_owner(&self) -> Option<crate::kernel::supervisor::OwnedPid> {
        self.privileged
    }

    #[cfg(any(test, target_os = "macos"))]
    pub(crate) const fn bind_privileged(&mut self, owner: crate::kernel::supervisor::OwnedPid) {
        if self.privileged.is_none()
            && self.extension.is_none()
            && self.process.is_none()
            && self.started_at.is_some()
        {
            self.privileged = Some(owner);
        }
    }

    #[must_use]
    pub const fn take_process(&mut self) -> Option<ManagedChild> {
        if self.extension.is_some() {
            return None;
        }
        self.process.take()
    }
    #[must_use]
    pub fn last_secret(&self) -> &str {
        &self.last_secret
    }
    #[must_use]
    pub fn last_config_path(&self) -> Option<&str> {
        self.last_config_path.as_deref()
    }
    #[must_use]
    pub fn last_custom_args(&self) -> Option<&[String]> {
        self.last_custom_args.as_deref()
    }
    #[must_use]
    pub const fn last_port(&self) -> Option<u16> {
        self.last_port
    }
    pub(crate) fn runtime_facts(&self) -> RuntimeFacts {
        let mut facts = self.runtime_facts;
        if let Some(patch) = self.applied().and_then(|config| config.tun_patch) {
            facts.tun_enabled = patch.enabled.map_or(Fact::Unknown, Fact::Kernel);
        }
        facts
    }
    #[must_use]
    pub const fn last_proxy_endpoint(&self) -> Option<ProxyEndpoint> {
        match self.runtime_facts.endpoint {
            Fact::Kernel(value) | Fact::Observed(value) => value,
            // Preserve the existing fallback only for the bundled kernel.
            Fact::Expected(value) if matches!(self.kernel, KernelKind::Mihomo) => value,
            Fact::Expected(_) | Fact::Unknown => None,
        }
    }
    #[must_use]
    pub const fn speed_test_listener(&self) -> Option<&crate::speed_test::Listener> {
        self.speed_test_listener.as_ref()
    }
    #[must_use]
    pub const fn speed_test_group_owned(&self) -> Option<bool> {
        self.speed_test_group_owned
    }
    pub fn set_speed_test_group_owned(&mut self, owned: Option<bool>) {
        if self.extension.is_some() {
            return;
        }
        // None also represents conflicting ownership after an uncertain
        // reload. It must retire an old claim, not preserve stale ownership.
        self.speed_test_group_owned = if self.runtime_reload_unconfirmed {
            self.speed_test_group_owned
                .filter(|before| owned == Some(*before))
        } else {
            owned
        };
    }
    #[must_use]
    pub const fn kernel(&self) -> KernelKind {
        self.kernel
    }
    #[must_use]
    pub const fn applied(&self) -> Option<&AppliedConfig> {
        self.applied.as_ref()
    }
    #[must_use]
    pub const fn run_ref(&self) -> Option<RunRef> {
        if let Some(session) = &self.extension {
            return Some(session.owner.run);
        }
        match &self.applied {
            Some(config) => Some(config.run),
            None => None,
        }
    }
    /// Take only a reference under the state lock. Compare the full input
    /// outside it and check the same accepted generation before publication.
    pub(crate) fn profile_input(&self) -> Option<std::sync::Arc<AcceptedText>> {
        let applied = self.applied()?;
        let profile = applied.text.profile.as_ref()?;
        (!self.runtime_reload_unconfirmed()
            && self.run_ref() == Some(applied.run)
            && self.last_config_path() == Some(profile.name.as_str()))
        .then(|| std::sync::Arc::clone(&applied.text))
    }
    #[must_use]
    pub fn confirmed_runtime_config(&self) -> Option<&str> {
        self.applied.as_ref().map(|config| config.text.base())
    }
    /// Some paths already number their candidates under the config lock.
    /// A late confirmation may not replace a newer approved delivery.
    pub(crate) const fn accepts_revision(&self, revision: Option<u64>) -> bool {
        if self.extension.is_some() {
            return false;
        }
        match (self.run_ref(), revision) {
            (Some(run), Some(incoming)) => incoming > run.apply,
            _ => true,
        }
    }
    pub fn set_confirmed_runtime_config(&mut self, config: Option<String>) {
        let dns = config.as_deref().and_then(|text| {
            let value = serde_yaml::from_str(text).ok()?;
            Some(crate::kernel::state::EffectiveDns::read(&value, false))
        });
        self.record_applied(
            config.map(AcceptedText::new),
            None,
            RenderReport::default(),
            dns.unwrap_or_default(),
        );
    }
    pub(crate) fn record_applied(
        &mut self,
        config: Option<AcceptedText>,
        revision: Option<u64>,
        report: RenderReport,
        dns: crate::kernel::state::EffectiveDns,
    ) {
        if self.extension.is_some() {
            return;
        }
        self.applied = if self.runtime_reload_unconfirmed {
            None
        } else {
            config.map(|text| AppliedConfig {
                run: RunRef::new(
                    self.instance_revision,
                    revision.unwrap_or_else(crate::config_manager::next_reload_revision),
                ),
                text: std::sync::Arc::new(text),
                tun_patch: None,
                dns,
                report,
            })
        };
        if let (Some(child), Some(run)) = (self.process(), self.run_ref()) {
            child.update_run(run);
        }
    }
    #[must_use]
    pub const fn runtime_reload_unconfirmed(&self) -> bool {
        self.runtime_reload_unconfirmed
    }
    pub fn mark_runtime_reload_unconfirmed(&mut self) {
        if self.extension.is_some() {
            return;
        }
        // A timed-out request can land after a later same-process reload.
        // Only replacing the process proves that request can no longer apply.
        self.runtime_reload_unconfirmed = true;
        self.applied = None;
        self.speed_test_listener = None;
    }
    #[must_use]
    pub const fn dns_overlay_applied(&self) -> bool {
        matches!(&self.applied, Some(config) if config.dns.overlay)
    }
    #[must_use]
    pub fn last_log_path(&self) -> Option<&str> {
        self.last_log_path.as_deref()
    }

    pub fn set_process(&mut self, p: Option<ManagedChild>) {
        if self.extension.is_none() {
            #[cfg(any(test, target_os = "macos"))]
            if p.is_some() {
                self.privileged = None;
            }
            self.process = p;
        }
    }
    pub fn set_last_secret(&mut self, s: String) {
        if self.extension.is_some() {
            return;
        }
        self.last_secret = s;
    }
    pub fn set_last_config_path(&mut self, p: Option<String>) {
        if self.extension.is_some() {
            return;
        }
        self.last_config_path = p;
    }
    pub fn set_last_custom_args(&mut self, a: Option<Vec<String>>) {
        if self.extension.is_some() {
            return;
        }
        self.last_custom_args = a;
    }
    pub fn set_last_port(&mut self, p: Option<u16>) {
        if self.extension.is_some() {
            return;
        }
        self.last_port = p;
        // Every newly published/stopped core needs its own listener confirmation.
        self.speed_test_listener = None;
        self.speed_test_group_owned = None;
        self.applied = None;
    }
    pub const fn set_last_proxy_endpoint(&mut self, p: Option<ProxyEndpoint>) {
        if self.extension.is_some() {
            return;
        }
        self.runtime_facts = RuntimeFacts::expected(p);
    }
    pub(crate) const fn set_runtime_facts(&mut self, facts: RuntimeFacts) {
        if self.extension.is_some() {
            return;
        }
        self.runtime_facts = facts;
    }
    pub fn set_speed_test_listener(&mut self, listener: Option<crate::speed_test::Listener>) {
        if self.extension.is_some() {
            return;
        }
        self.speed_test_listener = if self.runtime_reload_unconfirmed {
            None
        } else {
            listener
        };
    }
    pub fn set_last_log_path(&mut self, p: Option<String>) {
        if self.extension.is_some() {
            return;
        }
        self.last_log_path = p;
    }
    #[must_use]
    pub const fn started_at(&self) -> Option<std::time::Instant> {
        self.started_at
    }
    pub fn set_started_at(&mut self, t: Option<std::time::Instant>) {
        if self.extension.is_some() {
            return;
        }
        if self.started_at != t {
            #[cfg(any(test, target_os = "macos"))]
            {
                self.privileged = None;
            }
            self.applied = None;
            self.instance_revision = self.instance_revision.wrapping_add(1);
            self.runtime_reload_unconfirmed = false;
        }
        self.started_at = t;
    }
    #[must_use]
    pub const fn instance_revision(&self) -> u64 {
        self.instance_revision
    }
}
pub struct CoreState(pub Mutex<CoreData>);

#[derive(Clone)]
pub struct AppPaths {
    pub app_data_dir: PathBuf,
    pub core_dir: PathBuf,
    pub profiles_dir: PathBuf,
}

/// Startup, update and elevated restart return only a generation receipt.
/// Controller and profile data stay on the authorized session channel.
#[derive(Default, serde::Serialize)]
pub struct CoreStartResult {
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub managed: bool,
    pub run: Option<RunRef>,
    /// `true` when `start_core` reused an already-running core instance on the
    /// same config (e.g. lightweight-mode reopen or `WebView2` crash recovery)
    /// instead of spawning a new core process.
    pub already_running: bool,
    /// `true` when `already_running` is `true` and a full combined Prism +
    /// overrides rebuild has already been confirmed on this exact core
    /// instance, allowing the recreated frontend to skip the redundant startup
    /// rebuild.
    pub prism_already_applied: bool,
}

impl CoreStartResult {
    /// Sample while the start lock still excludes the next process.
    pub(crate) fn published(state: &CoreState) -> Self {
        let run = state.0.lock().ok().and_then(|core| {
            core.run_ref().filter(|run| {
                core.started_at().is_some()
                    && core.instance_revision() == run.instance
                    && core.extension_session().is_none()
                    && !core.runtime_reload_unconfirmed()
            })
        });
        Self {
            run,
            ..Self::default()
        }
    }
}

#[derive(serde::Serialize)]
pub struct ReadLogResult {
    pub lines: Vec<String>,
    pub next_offset: u64,
    pub file_size: u64,
    pub has_more: bool,
    /// True when the log file was rotated (new file, smaller than requested offset).
    /// Frontend should reset its buffer and offset on receiving this signal.
    pub rotated: bool,
}

pub mod config_manager;
pub mod core_log;
pub mod core_process;
pub mod crypto;
pub mod fetch_util;
pub(crate) mod kernel_preference;
mod log_export;
pub mod log_writer;
pub mod network_optim;
#[cfg(any(target_os = "linux", windows, target_os = "macos"))]
pub(crate) mod resume;
#[cfg(any(test, target_os = "macos"))]
pub(crate) mod root_candidate;
pub mod secure_io;
#[cfg(test)]
mod start_lock_test;
pub mod subscription;
pub mod subscription_scheduler;
#[cfg(test)]
pub mod subscription_scheduler_test;
pub mod tun_manager;

// Re-export all public items from submodules so that `pub use core::*` in core_manager.rs works
pub use config_manager::{
    delete_config, export_logs, list_configs, open_config_folder, open_log_folder,
    profile_file_is_absent, read_config_file, rename_config, update_config_url,
    update_subscription_fetch_as, update_subscription_interval,
    update_subscription_private_network, update_subscription_ua, write_config_file,
};
pub use core_log::read_core_log;
pub use core_process::{
    core_binary_name, ensure_app_storage, ensure_executable, get_core_exe_path, get_core_uptime,
    get_core_version, resolve_app_paths, start_core, stop_core, stop_core_inner,
    DEFAULT_MIXED_PORT,
};
pub use crypto::{
    decrypt_all_profiles, encrypt_all_profiles, is_machine_key_persisted, read_profile_file,
    save_profile_file, update_profile_file, update_profile_file_resolved_within,
    write_profile_file,
};
pub use secure_io::write_file_secure;
pub use subscription::{download_sub, download_sub_batch, fetch_text};
pub(crate) use tun_manager::grant_linux_tun_permission;
pub use tun_manager::{
    disable_tun_cmd, init_tun_mode_from_config, is_tun_mode, is_tun_toggling,
    kill_all_mihomo_as_root_cmd, kill_managed_root_mihomo_as_root, last_root_core_exe,
    record_root_core_exe, release_tun_toggle, set_tun_enabled, set_tun_mode,
    try_acquire_tun_toggle,
};

#[cfg(test)]
mod runtime_fact_tests {
    use super::*;

    #[test]
    fn ordinary_start_receipt_exposes_only_the_confirmed_generation() {
        let mut core = CoreData::new();
        core.set_started_at(Some(std::time::Instant::now()));
        core.set_last_secret("private".to_owned());
        core.set_last_port(Some(1234));
        core.set_last_config_path(Some("private.yaml".to_owned()));
        core.set_confirmed_runtime_config(Some("rules: []".to_owned()));
        let run = core.run_ref().unwrap();
        let slot = CoreState(Mutex::new(core));
        let receipt = CoreStartResult::published(&slot);
        slot.0.lock().unwrap().mark_runtime_reload_unconfirmed();
        assert!(CoreStartResult::published(&slot).run.is_none());
        assert_eq!(
            serde_json::to_value(receipt).unwrap(),
            serde_json::json!({"run": run, "already_running": false, "prism_already_applied": false})
        );
    }

    #[test]
    fn extension_endpoints_require_confirmation_before_system_proxy_use() {
        let mut core = CoreData::new();
        let endpoint = Some(ProxyEndpoint::socks5h(1080));
        core.set_last_proxy_endpoint(endpoint);
        assert_eq!(core.last_proxy_endpoint(), endpoint);
        core.kernel = KernelKind::SingBox;
        assert_eq!(core.last_proxy_endpoint(), None);
        core.set_runtime_facts(RuntimeFacts {
            endpoint: Fact::Observed(endpoint),
            ..RuntimeFacts::UNKNOWN
        });
        assert_eq!(core.last_proxy_endpoint(), endpoint);
        core.set_last_proxy_endpoint(Some(ProxyEndpoint::http(1080)));
        assert_eq!(core.last_proxy_endpoint(), None);
    }
}
