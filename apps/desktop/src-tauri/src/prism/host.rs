//! `ZephyrPrismHost` --- bridges Prism Engine to Zephyr's internal state.

use tauri::Manager as _;

use clash_prism_extension::{ApplyStatus, CoreInfo, PrismEvent, PrismHost, ProfileInfo};

use crate::backend_event::{codes, lock_best_effort, lock_critical, BackendModule};
use crate::core_manager::core::MAX_RESPONSE_SIZE;
use crate::core_manager::{ensure_app_storage, read_profile_file, write_file_secure, MihomoState};
use zephyr_core::config::sanitizer::validate_path_within_dir;

use super::prism_data_dir;
use super::types::sanitize_filename;

// ── Thread-confined HTTP status bridge for ext.apply() ───────────────────
// (WiFi SSID detection now lives in network_coordinator)

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::sync::Mutex;

use sha2::{Digest as _, Sha256};

static RULE_ANNOTATIONS_CONFIRMED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
static RULE_ANNOTATIONS_REVISION: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);
static COMPILED_RUNTIME_RULES: Mutex<Option<serde_yaml::Value>> = Mutex::new(None);
static RULE_INSERT_CACHE_INVALIDATED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
static RULE_INSERT_CACHE_REVISION: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);
static RULE_OUTPUT_CONFIRMED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
/// `CoreData::instance_revision()` for which a full combined (`with_overrides = true`)
/// Prism rebuild has been confirmed via HTTP 2xx hot-reload. `0` means none confirmed.
static CONFIRMED_COMBINED_REBUILD_CORE_REV: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);
/// Monotonic generation bumped whenever any Prism input (profile, rule file,
/// override metadata/content, or non-combined apply) is mutated or invalidated.
/// Capturing this before a combined rebuild prevents an in-flight rebuild that
/// compiled stale inputs from marking itself confirmed after a concurrent edit.
static PRISM_INPUT_GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
/// Serializes writers to `PRISM_INPUT_GENERATION`, `CONFIRMED_COMBINED_REBUILD_CORE_REV`,
/// and `CONFIRMED_COMBINED_INPUT_SNAPSHOT` so confirmation cannot race a concurrent
/// invalidation, while atomic fast-path readers remain 100% lock-free.
static COMBINED_REBUILD_WRITE_LOCK: Mutex<()> = Mutex::new(());

/// Snapshot of the non-`.prism.yaml` inputs (active profile file, override
/// files and `meta.json`, and effective `GlobalPreferences`) used by the last
/// confirmed combined rebuild. Compared on `start_core` reuse (off `MihomoState`)
/// so external file edits or `patch_settings` changes never skip a required rebuild.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CombinedInputSnapshot {
    active_profile: Option<(String, [u8; 32])>,
    override_files: BTreeMap<String, [u8; 32]>,
    global_prefs: Option<crate::core_manager::core::core_process::GlobalPreferences>,
}

static CONFIRMED_COMBINED_INPUT_SNAPSHOT: Mutex<Option<CombinedInputSnapshot>> = Mutex::new(None);

/// Invalidate only the compiled rule-insertion cache (used during candidate
/// preparation inside `prism_rebuild` itself, without bumping
/// `PRISM_INPUT_GENERATION` for external input mutations).
pub(crate) fn invalidate_rule_insert_cache_only() {
    RULE_INSERT_CACHE_INVALIDATED.store(true, std::sync::atomic::Ordering::SeqCst);
    RULE_OUTPUT_CONFIRMED.store(false, std::sync::atomic::Ordering::SeqCst);
}

pub(crate) fn invalidate_rule_insert_cache() {
    invalidate_rule_insert_cache_only();
    clear_combined_rebuild_confirmed();
}

/// A restored file does not restore the dependency's candidate annotations.
/// Discard their promotion evidence until another complete compilation.
pub(crate) fn discard_compiled_rule_annotations() {
    let mut rules = COMPILED_RUNTIME_RULES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut sources = COMPILED_RULE_SOURCES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    set_rule_annotations_confirmed(false);
    *rules = None;
    drop(rules);
    sources.clear();
    drop(sources);
}

pub(crate) fn mark_rule_insert_cache_current() {
    RULE_INSERT_CACHE_REVISION.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    RULE_INSERT_CACHE_INVALIDATED.store(false, std::sync::atomic::Ordering::SeqCst);
}

pub(crate) fn rule_insert_cache_revision() -> u64 {
    RULE_INSERT_CACHE_REVISION.load(std::sync::atomic::Ordering::SeqCst)
}

pub(crate) fn require_current_rule_insert_cache() -> Result<(), String> {
    require_valid_rule_insert_cache()?;
    if !rule_annotations_confirmed() {
        return Err(
            "Rule insertion requires a confirmed compilation with source attribution. Reapply rules or edit the rule file instead."
                .to_owned(),
        );
    }
    Ok(())
}

pub(crate) fn require_current_rule_output() -> Result<(), String> {
    require_valid_rule_insert_cache()?;
    if !RULE_OUTPUT_CONFIRMED.load(std::sync::atomic::Ordering::SeqCst)
        && !rule_annotations_confirmed()
    {
        return Err(
            "Rule insertion requires confirmed runtime output. Reapply rules or edit the rule file instead."
                .to_owned(),
        );
    }
    Ok(())
}

fn require_valid_rule_insert_cache() -> Result<(), String> {
    if RULE_INSERT_CACHE_INVALIDATED.load(std::sync::atomic::Ordering::SeqCst) {
        return Err(
            "The compiled insertion cache is stale. Reapply rules or edit the rule file instead."
                .to_owned(),
        );
    }
    Ok(())
}

// Captured before ext.apply while RUN_CONFIG_LOCK excludes source
// writers. A failed/deferred reload leaves these candidates untrusted; only a
// confirmed reload enables edits against them.
#[derive(Clone, PartialEq, Eq)]
struct RuleSourceSnapshot {
    digest: [u8; 32],
    target: std::path::PathBuf,
}

impl RuleSourceSnapshot {
    fn matches(&self, content: &str, target: &std::path::Path) -> bool {
        let digest: [u8; 32] = Sha256::digest(content.as_bytes()).into();
        self.digest == digest && self.target == target
    }
}

static COMPILED_RULE_SOURCES: Mutex<BTreeMap<String, RuleSourceSnapshot>> =
    Mutex::new(BTreeMap::new());

fn compiled_rule_sources(
    app: &tauri::AppHandle,
) -> Result<BTreeMap<String, RuleSourceSnapshot>, String> {
    let directory = prism_data_dir(app)?;
    let entries = std::fs::read_dir(&directory)
        .map_err(|error| format!("Failed to snapshot compiled rule sources: {error}"))?;
    let mut sources = BTreeMap::new();
    for result in entries {
        let entry = result.map_err(|error| format!("Failed to read rule entry: {error}"))?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.ends_with(".prism.yaml") && entry.path().is_file() {
            let target = entry
                .path()
                .canonicalize()
                .map_err(|error| format!("Failed to resolve rule source '{name}': {error}"))?;
            let content = std::fs::read(&target)
                .map_err(|error| format!("Failed to snapshot rule source '{name}': {error}"))?;
            sources.insert(
                name,
                RuleSourceSnapshot {
                    digest: Sha256::digest(&content).into(),
                    target,
                },
            );
        }
    }
    Ok(sources)
}

pub(crate) fn rule_source_matches(
    filename: &str,
    content: &str,
    target: &std::path::Path,
) -> Result<bool, String> {
    let sources = COMPILED_RULE_SOURCES
        .lock()
        .map_err(|error| format!("Compiled rule source lock poisoned: {error}"))?;
    Ok(rule_annotations_confirmed()
        && sources
            .get(filename)
            .is_some_and(|source| source.matches(content, target)))
}

pub(crate) fn set_rule_annotations_confirmed(confirmed: bool) {
    if !confirmed {
        RULE_ANNOTATIONS_REVISION.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }
    RULE_ANNOTATIONS_CONFIRMED.store(confirmed, std::sync::atomic::Ordering::SeqCst);
}

#[must_use]
pub(crate) fn rule_annotations_revision() -> u64 {
    RULE_ANNOTATIONS_REVISION.load(std::sync::atomic::Ordering::SeqCst)
}

fn runtime_rules(config: &str) -> Result<serde_yaml::Value, String> {
    let yaml = serde_yaml::from_str(config).map_err(|error| error.to_string())?;
    effective_runtime_rules(&yaml)
}

pub(crate) fn effective_runtime_rules(
    yaml: &serde_yaml::Value,
) -> Result<serde_yaml::Value, String> {
    // Resolve from the original mapping: flattening a nested merge sequence
    // can turn a later source into a direct key and reverse its precedence.
    let mapping = untagged(yaml)
        .as_mapping()
        .ok_or("Runtime config must be a mapping")?;
    Ok(
        zephyr_core::config::sanitizer::merged_mapping_get(mapping, "rules", 0)
            .cloned()
            .unwrap_or_default(),
    )
}

pub(crate) fn confirm_compiled_rule_annotations(app: &tauri::AppHandle) {
    if crate::prism::runtime_reload_unconfirmed(app) {
        set_rule_annotations_confirmed(false);
        return;
    }
    let matches = ensure_app_storage(app)
        .and_then(|paths| {
            std::fs::read_to_string(paths.core_dir.join("run_config.yaml"))
                .map_err(|error| error.to_string())
        })
        .and_then(|content| runtime_rules(&content))
        .is_ok_and(|rules| {
            COMPILED_RUNTIME_RULES
                .lock()
                .is_ok_and(|compiled| compiled.as_ref() == Some(&rules))
        });
    set_rule_annotations_confirmed(matches);
    RULE_OUTPUT_CONFIRMED.store(matches, std::sync::atomic::Ordering::SeqCst);
}

#[must_use]
pub(crate) fn rule_annotations_confirmed() -> bool {
    RULE_ANNOTATIONS_CONFIRMED.load(std::sync::atomic::Ordering::SeqCst)
}

/// Current monotonic generation of Prism compilation inputs (profiles, rule
/// files, overrides). Callers capture this before compiling a combined rebuild
/// and pass it to [`mark_combined_rebuild_confirmed_if_unchanged`].
#[must_use]
pub(crate) fn current_prism_input_generation() -> u64 {
    PRISM_INPUT_GENERATION.load(std::sync::atomic::Ordering::SeqCst)
}

/// Capture SHA-256 digests of the active profile file and override content files
/// (`*.js`, `*.yaml`, `*.yml`, and optionally `meta.json`) on disk.
///
/// Skipping `*.log` and `*.log.json` execution logs prevents post-rebuild log
/// writes (`finish_rebuild_logs` -> `{id}.log.json`) from falsely invalidating
/// the snapshot.
pub(crate) fn capture_combined_input_digests(
    app: &tauri::AppHandle,
    active_config: Option<&str>,
    include_meta: bool,
) -> Option<CombinedInputSnapshot> {
    let paths = ensure_app_storage(app).ok()?;
    let active_profile = if let Some(name) = active_config {
        let profile_path = paths.profiles_dir.join(name);
        validate_path_within_dir(&profile_path, &paths.profiles_dir).ok()?;
        let bytes = std::fs::read(&profile_path).ok()?;
        Some((name.to_owned(), Sha256::digest(&bytes).into()))
    } else {
        None
    };

    let mut override_files = BTreeMap::new();
    if let Some(prism_state) = app.try_state::<crate::prism::PrismState>() {
        let dir = prism_state.get_overrides_dir().ok()?;
        collect_override_input_digests(&dir, include_meta, &mut override_files)?;
    }

    let global_prefs = app
        .try_state::<crate::SettingsState>()
        .map(|state| lock_best_effort(&state.0).to_global_prefs());

    Some(CombinedInputSnapshot {
        active_profile,
        override_files,
        global_prefs,
    })
}

fn collect_override_input_digests(
    dir: &std::path::Path,
    include_meta: bool,
    out: &mut BTreeMap<String, [u8; 32]>,
) -> Option<()> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Some(()),
        Err(_) => return None,
    };
    for result in entries {
        let entry = result.ok()?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.ends_with(".log")
            || name.ends_with(".log.json")
            || (!include_meta && name == "meta.json")
        {
            continue;
        }
        let path = entry.path();
        if path.is_file() {
            let bytes = std::fs::read(&path).ok()?;
            out.insert(name, Sha256::digest(&bytes).into());
        }
    }
    Some(())
}

/// Attach `meta.json`'s post-bookkeeping digest to a pre-compile snapshot after
/// `confirm_pending_removals` finishes.
pub(crate) fn attach_override_meta_digest(
    app: &tauri::AppHandle,
    mut snapshot: CombinedInputSnapshot,
) -> Option<CombinedInputSnapshot> {
    let Some(prism_state) = app.try_state::<crate::prism::PrismState>() else {
        return Some(snapshot);
    };
    let dir = prism_state.get_overrides_dir().ok()?;
    let meta_path = dir.join("meta.json");
    match std::fs::read(&meta_path) {
        Ok(bytes) => {
            snapshot
                .override_files
                .insert("meta.json".to_owned(), Sha256::digest(&bytes).into());
            Some(snapshot)
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Some(snapshot),
        Err(_) => None,
    }
}

/// Record that a full combined Prism + overrides rebuild succeeded and was
/// confirmed live on `core_revision`, ONLY if no Prism input mutation occurred
/// since `expected_input_generation` was captured before compilation began.
pub(crate) fn mark_combined_rebuild_confirmed_if_unchanged(
    core_revision: u64,
    expected_input_generation: u64,
    input_snapshot: Option<CombinedInputSnapshot>,
) -> bool {
    if core_revision == 0 {
        return false;
    }
    let _guard = COMBINED_REBUILD_WRITE_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if PRISM_INPUT_GENERATION.load(std::sync::atomic::Ordering::SeqCst) != expected_input_generation
    {
        return false;
    }
    *CONFIRMED_COMBINED_INPUT_SNAPSHOT
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = input_snapshot;
    CONFIRMED_COMBINED_REBUILD_CORE_REV.store(core_revision, std::sync::atomic::Ordering::SeqCst);
    true
}

/// Clear the confirmed combined-rebuild revision and advance
/// `PRISM_INPUT_GENERATION` so any in-flight combined rebuild that compiled
/// pre-mutation inputs cannot subsequently mark itself confirmed.
pub(crate) fn clear_combined_rebuild_confirmed() {
    let _guard = COMBINED_REBUILD_WRITE_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    // Clear the confirmed core revision FIRST so lock-free readers immediately
    // observe invalidation, then advance input generation to reject stale builds.
    CONFIRMED_COMBINED_REBUILD_CORE_REV.store(0, std::sync::atomic::Ordering::SeqCst);
    *CONFIRMED_COMBINED_INPUT_SNAPSHOT
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    PRISM_INPUT_GENERATION.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
}

/// Returns `true` when the running core at `core_revision` already has a
/// confirmed full combined Prism + overrides build active with matching rule
/// annotations and no unconfirmed reload in flight.
///
/// Lock-free (pure atomic reads) so callers holding `MihomoState` can query it
/// safely without lock-ordering issues.
#[must_use]
pub(crate) fn is_combined_rebuild_confirmed_for_core(
    core_revision: u64,
    runtime_reload_unconfirmed: bool,
) -> bool {
    core_revision != 0
        && !runtime_reload_unconfirmed
        && CONFIRMED_COMBINED_REBUILD_CORE_REV.load(std::sync::atomic::Ordering::Acquire)
            == core_revision
        && rule_annotations_confirmed()
}

/// Returns `true` when the `.prism.yaml` rule files, active profile file, and
/// override files on disk all match the exact SHA-256 snapshots captured for
/// the last confirmed combined rebuild.
///
/// Detects external edits (e.g. modifying a `.prism.yaml` rule file, active
/// profile via "Open Config Folder", or override file outside the app) so a
/// reopened window never skips a required rebuild.
#[must_use]
pub(crate) fn compiled_inputs_match_disk(
    app: &tauri::AppHandle,
    active_config: Option<&str>,
) -> bool {
    let Ok(current_rules) = compiled_rule_sources(app) else {
        return false;
    };
    let rules_match = COMPILED_RULE_SOURCES
        .lock()
        .is_ok_and(|expected| *expected == current_rules);
    if !rules_match {
        return false;
    }
    let Some(current_inputs) = capture_combined_input_digests(app, active_config, true) else {
        return false;
    };
    CONFIRMED_COMBINED_INPUT_SNAPSHOT
        .lock()
        .is_ok_and(|expected| expected.as_ref() == Some(&current_inputs))
}

/// Returns `true` when the current thread is assembling a `prism_rebuild(combined = true)`
/// candidate inside [`CombinedRebuildCandidateGuard`].
#[must_use]
pub(crate) fn is_in_combined_rebuild_candidate() -> bool {
    IN_COMBINED_REBUILD_CANDIDATE.with(Cell::get)
}

thread_local! {
    static CURRENT_APPLY_HTTP_STATUS: Cell<Option<u16>> = const { Cell::new(None) };
    static CURRENT_APPLY_PUBLISHED: Cell<bool> = const { Cell::new(false) };
    static PENDING_RULE_SOURCES: RefCell<Option<BTreeMap<String, RuleSourceSnapshot>>> = const { RefCell::new(None) };
    static DEFER_RELOAD: Cell<bool> = const { Cell::new(false) };
    static IN_COMBINED_REBUILD_CANDIDATE: Cell<bool> = const { Cell::new(false) };
}

/// Scopes candidate assembly exclusively to `prism_rebuild(combined = true)` so
/// internal JS/selection writes preserve `PRISM_INPUT_GENERATION` while other
/// `DeferredReloadGuard` callers (such as `override_apply_all_locked`) still
/// invalidate combined-rebuild confirmation.
pub(crate) struct CombinedRebuildCandidateGuard {
    previous: bool,
    _marker: std::marker::PhantomData<std::rc::Rc<()>>,
}

impl CombinedRebuildCandidateGuard {
    #[must_use]
    pub(crate) fn enter() -> Self {
        Self {
            previous: IN_COMBINED_REBUILD_CANDIDATE.with(|value| value.replace(true)),
            _marker: std::marker::PhantomData,
        }
    }
}

impl Drop for CombinedRebuildCandidateGuard {
    fn drop(&mut self) {
        IN_COMBINED_REBUILD_CANDIDATE.with(|value| value.set(self.previous));
    }
}

/// Compile a whole candidate on one blocking thread before reloading it.
pub(crate) struct DeferredReloadGuard {
    previous: bool,
    _marker: std::marker::PhantomData<std::rc::Rc<()>>,
}

impl DeferredReloadGuard {
    #[must_use]
    pub(crate) fn enter() -> Self {
        Self {
            previous: DEFER_RELOAD.with(|value| value.replace(true)),
            _marker: std::marker::PhantomData,
        }
    }
}

impl Drop for DeferredReloadGuard {
    fn drop(&mut self) {
        DEFER_RELOAD.with(|value| value.set(self.previous));
    }
}

pub(crate) fn set_current_apply_http_status(status: Option<u16>) {
    CURRENT_APPLY_HTTP_STATUS.with(|c| c.set(status));
}

#[must_use]
pub(crate) fn take_current_apply_http_status() -> Option<u16> {
    CURRENT_APPLY_HTTP_STATUS.with(Cell::take)
}

/// RAII Scope Guard for thread-confined HTTP status bridge during `ext.apply()`.
///
/// ### Hard Architectural Invariants:
/// 1. **Same-Thread Synchronous Execution**: `clash_prism_extension::Apply` and
///    `ZephyrPrismHost::apply_config` MUST execute synchronously on the exact same OS thread
///    as `HttpStatusGuard::enter()`. The thread-local bridge assumes no internal thread hopping
///    occurs inside `ext.apply()`.
/// 2. **Single-Flight Concurrency**: Mihomo `PUT /configs` is serialized by the Coordinator's
///    single-flight state machine, preventing concurrent overlapping rule applications.
/// 3. **Guaranteed RAII Cleanup**: Whether `ext.apply()` completes normally, returns `Err(?)`
///    via early return, or unwinds, `Drop` unconditionally clears the thread-local storage,
///    preventing Tokio worker thread reuse pollution.
pub(crate) struct HttpStatusGuard {
    taken: bool,
    // !Send marker: enforces at compile time that the guard cannot cross
    // thread boundaries. The thread-local `CURRENT_APPLY_HTTP_STATUS` is
    // only valid on the thread that called `enter()`.
    // `Rc<()>` is `!Send` and `!Sync`, which is stronger than `*const ()`
    // (the latter does not actually prevent `Send` auto-derivation).
    _marker: std::marker::PhantomData<std::rc::Rc<()>>,
}

impl HttpStatusGuard {
    #[must_use]
    pub fn enter() -> Self {
        CURRENT_APPLY_HTTP_STATUS.with(|c| c.set(None));
        CURRENT_APPLY_PUBLISHED.with(|published| published.set(false));
        PENDING_RULE_SOURCES.with(|sources| *sources.borrow_mut() = None);
        Self {
            taken: false,
            _marker: std::marker::PhantomData,
        }
    }

    /// Call immediately before ext.apply, under `RUN_CONFIG_LOCK`. Direct host
    /// writes such as `insert_rule` do not compile files and must not refresh this.
    pub(crate) fn capture_rule_sources(&self, app: &tauri::AppHandle) -> Result<(), String> {
        let sources = compiled_rule_sources(app)?;
        PENDING_RULE_SOURCES.with(|pending| *pending.borrow_mut() = Some(sources));
        Ok(())
    }

    #[must_use]
    pub fn take(mut self) -> Option<u16> {
        self.taken = true;
        take_current_apply_http_status()
    }

    pub(crate) fn published(&self) -> bool {
        CURRENT_APPLY_PUBLISHED.with(Cell::get)
    }
}

impl Drop for HttpStatusGuard {
    fn drop(&mut self) {
        CURRENT_APPLY_PUBLISHED.with(|published| published.set(false));
        PENDING_RULE_SOURCES.with(|sources| *sources.borrow_mut() = None);
        if !self.taken {
            let _ = take_current_apply_http_status();
        }
    }
}

pub(crate) struct ZephyrPrismHost {
    app: tauri::AppHandle,
}

impl ZephyrPrismHost {
    const MAX_HTTP_STATUS_LINE: usize = 8192;

    pub(crate) const fn new(app: tauri::AppHandle) -> Self {
        Self { app }
    }

    /// Establish the connection before publishing a candidate, without sending it.
    fn connect_reload(port: u16) -> Result<std::net::TcpStream, String> {
        let stream = std::net::TcpStream::connect_timeout(
            &std::net::SocketAddr::from(([127, 0, 0, 1], port)),
            std::time::Duration::from_secs(2),
        )
        .map_err(|error| format!("Reload could not reach the core before dispatch: {error}"))?;
        stream
            .set_read_timeout(Some(std::time::Duration::from_secs(5)))
            .ok();
        stream
            .set_write_timeout(Some(std::time::Duration::from_secs(5)))
            .ok();
        Ok(stream)
    }

    /// Synchronous HTTP PUT on the prepared local connection. Once the file has
    /// been saved, transport failure means an unknown reload rather than a
    /// failed file write, so extension callers still update their saved output.
    fn http_put(
        mut stream: std::net::TcpStream,
        port: u16,
        body: &str,
        bearer: &str,
    ) -> Option<u16> {
        use std::io::{Read as _, Write as _};

        let auth_header = if bearer.is_empty() {
            String::new()
        } else {
            format!("Authorization: Bearer {bearer}\r\n")
        };

        let request = format!(
            "PUT /configs?force=true HTTP/1.1\r\n\
             Host: 127.0.0.1:{port}\r\n\
             Content-Type: application/json\r\n\
             Content-Length: {}\r\n\
             Connection: close\r\n\
             {auth_header}\
             \r\n\
             {body}",
            body.len()
        );

        if stream.write_all(request.as_bytes()).is_err() {
            return None;
        }

        // Read response status line (first line only)
        let mut buf = [0u8; 256];
        let mut response = Vec::new();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() || response.len() >= Self::MAX_HTTP_STATUS_LINE + 2 {
                return None;
            }
            stream.set_read_timeout(Some(remaining)).ok()?;
            match stream.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => response.extend_from_slice(buf.get(..n).unwrap_or_default()),
            }
            // Stop after we have the status line
            if response.windows(2).any(|w| w == b"\r\n") {
                break;
            }
        }

        Self::parse_http_status(&response)
    }

    fn parse_http_status(response: &[u8]) -> Option<u16> {
        // A truncated status line cannot confirm whether a reload completed.
        let end = response.windows(2).position(|pair| pair == b"\r\n")?;
        if end > Self::MAX_HTTP_STATUS_LINE {
            return None;
        }
        let line = std::str::from_utf8(response.get(..end)?).ok()?;
        if line.contains(['\r', '\n']) {
            return None;
        }
        // Reject malformed status lines: require exactly "HTTP/<digit>.<digit>".
        // This rejects "HTTP/ 200 OK", "HTTP/nonsense 200 OK", "HTTP/1.",
        // "HTTP/1.1junk", etc.
        let mut parts = line.split_whitespace();
        let version = parts.next().unwrap_or("");
        let vb = version.as_bytes();
        if !(version.starts_with("HTTP/")
            && vb.len() == 8
            && vb.get(5).is_some_and(u8::is_ascii_digit)
            && vb.get(6) == Some(&b'.')
            && vb.get(7).is_some_and(u8::is_ascii_digit))
        {
            return None;
        }
        parts.next().and_then(|tok| {
            // Reject malformed status tokens: the token must be exactly
            // three ASCII digits (e.g. "204", not "0200" or "7").
            if tok.len() == 3 && tok.bytes().all(|b| b.is_ascii_digit()) {
                tok.parse::<u16>().ok()
            } else {
                None
            }
        })
    }
}

/// Same rule as `restore_unchanged_provider_paths` in the pipeline,
/// for the YAML values this path works with: a provider `path` /
/// `script-path` the script left exactly as it was in the running
/// config is restored after the import sanitizer strips it. The
/// script's own output is `modified`; the on-disk `run_config.yaml`
/// is `before`.
fn restore_unchanged_provider_paths_yaml(
    stripped: &mut serde_yaml::Value,
    modified: &serde_yaml::Value,
    before: &serde_yaml::Value,
) {
    // A tagged node wraps the real one: mihomo's decoder looks through
    // the tag, and so does the sanitizer that stripped these paths — so
    // every level this function reads (root, section, provider) must be
    // unwrapped, or the lookups below return None and the stripped
    // paths are never restored. Same unwrap as the
    // external-controller injection in `apply_config` below.
    let stripped_root = untagged_mut(stripped);
    let before_root = untagged(before);
    let modified_root = untagged(modified);
    for section in ["proxy-providers", "rule-providers"] {
        // Merge-aware: a whole section may live in a root `<<` merge
        // source, and the restore writes back into the mapping the
        // section actually lives in, not a flat copy at the root.
        let Some(stripped_providers) = stripped_root
            .as_mapping_mut()
            .and_then(|m| zephyr_core::config::sanitizer::merged_mapping_get_mut(m, section, 0))
            .and_then(|v| untagged_mut(v).as_mapping_mut())
        else {
            continue;
        };
        let Some(before_providers) = before_root
            .as_mapping()
            .and_then(|m| zephyr_core::config::sanitizer::merged_mapping_get(m, section, 0))
            .and_then(|v| untagged(v).as_mapping())
        else {
            continue;
        };
        let Some(modified_providers) = modified_root
            .as_mapping()
            .and_then(|m| zephyr_core::config::sanitizer::merged_mapping_get(m, section, 0))
            .and_then(|v| untagged(v).as_mapping())
        else {
            continue;
        };
        // Enumerate effective providers, not just direct keys: a
        // provider may live in the section's `<<` merge source, and
        // the strip reaches it there — iterating direct keys would
        // restore nothing for it and silently drop its path. The
        // lookups below are merge-aware too, so each provider is
        // compared and written back where it actually lives.
        for name in zephyr_core::config::sanitizer::merged_mapping_keys(stripped_providers) {
            let Some(before_provider) =
                zephyr_core::config::sanitizer::merged_mapping_get(before_providers, &name, 0)
            else {
                continue;
            };
            let Some(modified_provider) =
                zephyr_core::config::sanitizer::merged_mapping_get(modified_providers, &name, 0)
            else {
                continue;
            };
            let Some(provider) = zephyr_core::config::sanitizer::merged_mapping_get_mut(
                stripped_providers,
                &name,
                0,
            ) else {
                continue;
            };
            let (Some(provider_map), Some(before_map), Some(modified_map)) = (
                untagged_mut(provider).as_mapping_mut(),
                untagged(before_provider).as_mapping(),
                untagged(modified_provider).as_mapping(),
            ) else {
                continue;
            };
            // Compare per key, merge-aware: the script may change
            // something else about the provider (its interval, say)
            // while leaving `path` alone, and whole-provider equality
            // would then drop a path the script never touched. A key
            // counts as untouched only when its merged value — direct
            // or inherited through `<<` — is the same on both sides.
            // The value is written back flat: mihomo resolves a direct
            // key over a merge source, so the effective config is
            // unchanged even though the sanitizer also stripped the
            // inherited copy out of the merge source.
            for key in ["path", "script-path"] {
                let key_value = serde_yaml::Value::String(key.to_owned());
                if provider_map.contains_key(key_value.clone()) {
                    continue;
                }
                let Some(before_value) =
                    zephyr_core::config::sanitizer::merged_mapping_get(before_map, key, 0)
                else {
                    continue;
                };
                let modified_value =
                    zephyr_core::config::sanitizer::merged_mapping_get(modified_map, key, 0);
                if modified_value == Some(before_value) {
                    // A `path` means different things for different
                    // provider types — a file provider reads it, an
                    // http provider downloads into it — so a type
                    // change makes the old path a different path: only
                    // restore it when the type did not change. (A
                    // `script-path` has no such type-dependent meaning,
                    // so it keeps the plain per-key comparison.)
                    if key == "path" {
                        let before_type = zephyr_core::config::sanitizer::merged_mapping_get(
                            before_map, "type", 0,
                        );
                        let modified_type = zephyr_core::config::sanitizer::merged_mapping_get(
                            modified_map,
                            "type",
                            0,
                        );
                        if before_type.is_none() || before_type != modified_type {
                            continue;
                        }
                    }
                    provider_map.insert(key_value, before_value.clone());
                }
            }
        }
    }
}

/// Look through tagged values to the node they wrap.
fn untagged(value: &serde_yaml::Value) -> &serde_yaml::Value {
    let mut target = value;
    while let serde_yaml::Value::Tagged(tagged) = target {
        target = &tagged.value;
    }
    target
}

/// Look through tagged values to the node they wrap (mutable).
fn untagged_mut(value: &mut serde_yaml::Value) -> &mut serde_yaml::Value {
    let mut target = value;
    while let serde_yaml::Value::Tagged(tagged) = target {
        target = &mut tagged.value;
    }
    target
}

impl PrismHost for ZephyrPrismHost {
    // -- Required methods ----------------------------------------------------

    fn read_running_config(&self) -> Result<String, String> {
        let paths = ensure_app_storage(&self.app)?;
        std::fs::read_to_string(paths.core_dir.join("run_config.yaml"))
            .map_err(|e| format!("Failed to read running config: {e}"))
    }

    fn apply_config(&self, config: &str) -> Result<ApplyStatus, String> {
        let _runtime_epoch = super::pipeline::RuntimeWriteEpoch::enter();
        let paths = ensure_app_storage(&self.app)?;
        let run_config_path = paths.core_dir.join("run_config.yaml");

        // Hold the reload-and-reconcile sequence for this whole
        // reload, as the pipeline path does, from the generation
        // snapshot through the confirmation and the publication it
        // feeds. Taking the lock only for the reconciliation — the
        // earlier shape — left the snapshot and the PUT outside it: a
        // pipeline sequence that published in between bumped the
        // generation and voided this reload's confirmed result even
        // when this PUT was the later one, so the tray kept the earlier
        // publisher's state while the core ran this config. The guard
        // cannot be handed to the reconciliation thread (`MutexGuard`
        // is not `Send`), so it stays on this thread and that thread is
        // joined below while the guard is held; the thread-local HTTP
        // status is also set on this thread, before the join, exactly
        // as `apply_internal` expects. This thread already blocks its
        // caller under the Prism inner lock for the PUT; the join adds
        // the confirmation wait to that block, which is the price of
        // keeping the sequence ordered end to end.
        //
        // The managed endpoint is re-read just before it is injected
        // into the config below: a core restart while this waited for
        // the sequence lock changes the port and secret, and the filter
        // restores those same values into the config — a restart
        // between the injection and the PUT would otherwise leave the
        // file carrying the previous core's address and secret.
        let sequence = super::pipeline::acquire_reload_reconcile_lock();
        // The caller holds `RUN_CONFIG_LOCK` for the whole apply: all
        // four `ext.apply` sites take it before the Prism inner lock,
        // so the order is `RUN_CONFIG_LOCK` → inner → sequence
        // everywhere. This function must NOT take it itself — the mutex
        // is not re-entrant, and the batch/write/rebuild callers
        // already hold it on this thread, so taking it here would
        // deadlock instead of serializing. It is held for the whole
        // apply, through the write and the reload signal below.
        // Fail closed while a core start is in progress (see
        // `CORE_START_COUNT` in the pipeline): the start is replacing
        // `run_config.yaml` with fresh credentials, and an apply here
        // would write the previous run's port/secret back into the
        // file and fail the startup health check.
        if super::pipeline::core_start_in_progress() {
            return Err(
                "Prism apply refused: a core start or configuration reload is in progress"
                    .to_owned(),
            );
        }

        let is_shutting_down = || {
            self.app
                .try_state::<crate::network_coordinator::NetworkCoordinatorHandle>()
                .is_some_and(|c| c.is_shutdown())
        };
        if is_shutting_down() {
            return Err("Prism apply aborted: application is shutting down".to_owned());
        }

        // A script may add an unauthenticated control surface (such as
        // `external-controller-unix`) to the config it hands back; the
        // strip in `prepare_runtime_config` never sees Prism output, so
        // filter it here before the config is written and hot-reloaded.
        // The strip also removes provider `path` / `script-path` keys a
        // script may add: the import sanitizer strips those, and the
        // same rule applies to script output — otherwise a provider
        // path inside the core directory would be kept and reloaded,
        // and mihomo would load it. The TCP `external-controller` /
        // `secret` are left alone by the strip, because
        // `prepare_runtime_config` re-injects the managed values right
        // after. This writer has no such step, so a script that sets
        // `external-controller` to `0.0.0.0:9090` and clears `secret`
        // would reach the reload as-is. Restore the managed values
        // (read above, under the sequence lock) instead, while a core
        // is running: the written config then carries the controller
        // the app itself uses, never the script's. With the core
        // stopped there is nothing to restore, so the script's values
        // are written as-is — the next start regenerates the file from
        // the profile, so they are never loaded.
        // An unparsable input is rejected, not written as-is: the
        // single-document parser refuses multi-document input, so a
        // script output like `external-controller-unix: /tmp/x`
        // followed by `---` would otherwise be written raw — leaving
        // an unauthenticated control surface on disk for a later
        // restart to load, and possibly in the reload itself. The same
        // holds for a failed re-serialization. The previous config
        // keeps running; the script's output is reported as an error.
        let filtered;
        // Bound here so the PUT and the TUN confirmation below can use
        // the same values: assigned inside the parse arm, just before
        // they are injected (see below) — a start that begins during
        // the parse must not leave stale values in the file, and the
        // reload must talk to the core those values describe. `None`
        // means no core is running: the file is still written, but
        // without the injection and without a reload (see below).
        let endpoint: Option<(u16, String)>;
        let config_to_write: &str = match serde_yaml::from_str::<serde_yaml::Value>(config) {
            Ok(mut value) => {
                // The full import sanitizer, not just the control-plane
                // strip: it also removes provider `path` / `script-path`
                // keys (see the comment above) and `script` keys.
                // Snapshot the script's output first: the restore below
                // compares providers against it to tell a path the
                // script left alone from one the script set.
                let modified = value.clone();
                zephyr_core::config::sanitizer::remove_dangerous_keys_internal_pub(
                    &mut value, false,
                );
                // A provider path the script did not touch is not the
                // script's to remove: restore it from the running
                // config on disk, exactly as the pipeline path does.
                // Best-effort — if the file cannot be read or parsed,
                // the path simply stays stripped, as today.
                if let Ok(before_text) = self.read_running_config() {
                    if let Ok(before) = serde_yaml::from_str::<serde_yaml::Value>(&before_text) {
                        restore_unchanged_provider_paths_yaml(&mut value, &modified, &before);
                    }
                }
                let mut target = &mut value;
                while let serde_yaml::Value::Tagged(tagged) = target {
                    target = &mut tagged.value;
                }
                // Re-read the managed values here, just before injecting
                // them: a core start can begin after the check above (the
                // start path takes no lock this function holds), and the
                // values read then would be stale — writing them back
                // would undo the start's fresh credentials. Fail closed
                // if a start is in progress now. But a core that has
                // simply not published its controller yet is not an
                // error: it is stopped, not starting, and the next start
                // writes fresh credentials — so the file is still
                // written, without the injection and without a reload
                // (same rule as `write_running_config` in the pipeline).
                if super::pipeline::core_start_in_progress() {
                    return Err(
                        "Prism apply refused: a core start or configuration reload is in progress"
                            .to_owned(),
                    );
                }
                endpoint = {
                    let state = self.app.state::<MihomoState>();
                    let lock =
                        lock_critical(&state.0, BackendModule::Core, codes::CORE_LOCK_FAILED)?;
                    lock.last_port()
                        .map(|port| (port, lock.last_secret().to_owned()))
                };
                if let Some((port, secret)) = &endpoint {
                    if let serde_yaml::Value::Mapping(map) = target {
                        map.insert(
                            serde_yaml::Value::String("external-controller".to_owned()),
                            serde_yaml::Value::String(format!("127.0.0.1:{port}")),
                        );
                        map.insert(
                            serde_yaml::Value::String("secret".to_owned()),
                            serde_yaml::Value::String(secret.clone()),
                        );
                    }
                }
                if endpoint.is_some() {
                    // Check diagnostic collisions against the managed controller
                    // restored above, not an untrusted script replacement.
                    let held = crate::speed_test::held_port(&self.app);
                    crate::speed_test::with_running_port(held, || {
                        crate::speed_test::inject_for_runtime(target);
                    });
                }
                match serde_yaml::to_string(&value) {
                    Ok(text) => {
                        filtered = text;
                        &filtered
                    }
                    Err(e) => {
                        return Err(format!("Failed to serialize filtered Prism config: {e}"));
                    }
                }
            }
            Err(e) => {
                return Err(format!("Prism script output is not valid YAML: {e}"));
            }
        };

        // Re-check immediately before the write: a start that began
        // during the filter/serialize above would have its fresh
        // credentials overwritten by this write.
        if super::pipeline::core_start_in_progress() {
            return Err(
                "Prism apply refused: a core start or configuration reload is in progress"
                    .to_owned(),
            );
        }
        if is_shutting_down() {
            return Err("Prism apply aborted: application is shutting down".to_owned());
        }

        // A known connection failure must leave the file untouched. In
        // particular, insert_rule updates its cached output only after this
        // host returns success, so a saved write cannot fail at connection setup.
        let reload_stream = if DEFER_RELOAD.with(Cell::get) {
            None
        } else {
            endpoint
                .as_ref()
                .filter(|(port, _)| *port != 0)
                .map(|(port, _)| Self::connect_reload(*port))
                .transpose()?
        };

        // Only an actual ext.apply can supply source versions. A direct host
        // write must not attribute existing rules to a newer save-only draft.
        let sources = PENDING_RULE_SOURCES.with(|pending| pending.borrow_mut().take());
        let compiled = sources.is_some();
        let compiled_rules = if compiled {
            // Attribution is optional evidence. A merge form unsupported by
            // serde_yaml must not prevent the core accepting its own YAML.
            runtime_rules(config_to_write).ok()
        } else {
            None
        };
        let mut rules_snapshot = COMPILED_RUNTIME_RULES
            .lock()
            .map_err(|error| format!("Compiled rules lock poisoned: {error}"))?;
        let mut compiled_sources = COMPILED_RULE_SOURCES
            .lock()
            .map_err(|error| format!("Compiled rule source lock poisoned: {error}"))?;
        if is_shutting_down() {
            return Err("Prism apply aborted: application is shutting down".to_owned());
        }
        // Secure write (Unix 0600 / Windows DACL) through a temporary file:
        // a failed write leaves the config the core loaded intact.
        super::pipeline::write_runtime_candidate(&run_config_path, config_to_write)?;
        CURRENT_APPLY_PUBLISHED.with(|published| published.set(true));
        RULE_OUTPUT_CONFIRMED.store(false, std::sync::atomic::Ordering::SeqCst);
        set_rule_annotations_confirmed(false);
        // A direct (non-deferred) `apply_config` replaces `run_config.yaml` without
        // running the combined JS-overrides pipeline; invalidate combined-rebuild
        // confirmation so a recreated window does not skip applying overrides.
        if !DEFER_RELOAD.with(Cell::get) {
            clear_combined_rebuild_confirmed();
        }
        *rules_snapshot = compiled_rules;
        drop(rules_snapshot);
        if let Some(captured) = sources {
            *compiled_sources = captured;
        }
        drop(compiled_sources);

        let Some(connected_stream) = reload_stream else {
            set_current_apply_http_status(None);
            return Ok(ApplyStatus {
                files_saved: true,
                hot_reload_success: false,
                message: "Config saved; reload deferred".to_owned(),
                restarted: false,
            });
        };

        // Mihomo's PUT /configs expects a JSON body {"path": "..."} to reload
        // from disk — NOT the raw YAML config. Sending raw YAML with
        // Content-Type: application/json causes a silent 400 Bad Request.
        let body = serde_json::json!({ "path": run_config_path.to_string_lossy() }).to_string();
        // Snapshot the live-state generation before the reload: the PUT
        // below can block for seconds, and a snapshot taken only after
        // it returns would include a TUN preference recorded in the
        // meantime, letting the reconciliation below vouch for a result
        // that preference should have voided.
        let epoch = crate::core_manager::core::tun_manager::live_tun_state_epoch();
        // Hot-reload via mihomo REST API (PUT for full config replacement).
        // The endpoint was read above, under the sequence lock, so the
        // PUT talks to the same core the injected controller values
        // belong to. Stopped and deferred writes returned above without
        // attempting a reload; only a sent request can record a missing answer.
        // Synchronous HTTP PUT --- apply_config is a sync trait method that may be
        // called from non-tokio threads (e.g. WebView2 COM callbacks). Using
        // std::net avoids the "no reactor running" panic from block_on().
        if is_shutting_down() {
            set_current_apply_http_status(None);
            drop(sequence);
            return Ok(ApplyStatus {
                files_saved: true,
                hot_reload_success: false,
                message: "Config saved; reload skipped because application is shutting down"
                    .to_owned(),
                restarted: false,
            });
        }
        let mut confirmation_accepted = false;
        let http_status_code = if let Some((port, secret)) = &endpoint {
            let diagnostics = crate::speed_test::ReloadGuard::acquire();
            let requested_instance = {
                let state = self.app.state::<MihomoState>();
                let core = lock_best_effort(&state.0);
                (core.last_port() == Some(*port) && core.last_secret() == secret)
                    .then(|| core.started_at())
                    .flatten()
            };
            if is_shutting_down() {
                drop(diagnostics);
                set_current_apply_http_status(None);
                drop(sequence);
                return Ok(ApplyStatus {
                    files_saved: true,
                    hot_reload_success: false,
                    message: "Config saved; reload skipped because application is shutting down"
                        .to_owned(),
                    restarted: false,
                });
            }
            let code = Self::http_put(connected_stream, *port, &body, secret);
            if code.is_some_and(crate::network_coordinator::is_http_success) {
                confirmation_accepted = crate::speed_test::confirm_listener(
                    &self.app,
                    crate::speed_test::route_from_config(config_to_write),
                    *port,
                    secret,
                    requested_instance,
                );
                set_rule_annotations_confirmed(compiled && confirmation_accepted);
                drop(diagnostics);
                crate::speed_test::notify_reloaded(&self.app);
            } else if code.is_none() {
                crate::speed_test::reconcile_unknown_listener(
                    &self.app,
                    crate::speed_test::route_from_config(config_to_write).group_owned,
                    requested_instance,
                );
                drop(diagnostics);
                crate::speed_test::notify_reloaded(&self.app);
            }
            // A possibly dispatched request without an HTTP answer (the write
            // failed, or the core never replied) is recorded as 0, so
            // callers can tell it from "no reload was attempted" (None);
            // `reload_outcome` in prism.rs reports it as a failed reload
            // without an HTTP status.
            let reported = if code.is_some_and(crate::network_coordinator::is_http_success)
                && !confirmation_accepted
            {
                0
            } else {
                code.unwrap_or(0)
            };
            set_current_apply_http_status(Some(reported));
            code
        } else {
            set_current_apply_http_status(Some(0));
            None
        };
        let hot_reload_success = http_status_code
            .is_some_and(crate::network_coordinator::is_http_success)
            && confirmation_accepted;
        RULE_OUTPUT_CONFIRMED.store(hot_reload_success, std::sync::atomic::Ordering::SeqCst);

        let tray_refresh_needed = if hot_reload_success {
            // The reload succeeded, so the PUT ran and an endpoint
            // exists; the stopped-core path never reaches this branch
            // (`hot_reload_success` is false without a PUT).
            if let Some((port, secret)) = &endpoint {
                // This path hot-reloads on its own instead of going through
                // `trigger_hot_reload_and_reconcile_tun`, so it owes the same
                // reconciliation: a patch applied here can flip `tun.enable`
                // on the running core, and without it the tray keeps
                // reporting the recorded preference. Confirm the applied
                // state with the core first, exactly as the pipeline path
                // does — the file alone is never enough. The confirmation
                // runs on its own thread (`confirmed_tun_enabled` builds a
                // blocking reqwest client, which cannot run on a runtime
                // thread), joined while this thread holds the sequence
                // guard above, so no other sequence can publish between
                // this reload and its reconciliation.
                // Own the values before the spawn: the closure must be
                // 'static, and `endpoint` is dropped at the end of this
                // function — borrowing it into the thread does not
                // compile (E0597).
                let owned_port = *port;
                let owned_secret = secret.clone();
                let app = self.app.clone();
                let confirmation = std::thread::spawn(move || {
                    if let Some(applied) =
                        super::pipeline::confirmed_tun_enabled(owned_port, &owned_secret)
                    {
                        crate::core_manager::core::tun_manager::reconcile_tun_with_core(
                            &app, applied, epoch,
                        )
                    } else {
                        false
                    }
                });
                confirmation.join().unwrap_or(false)
            } else {
                false
            }
        } else {
            false
        };
        drop(sequence);
        if tray_refresh_needed {
            // The tray repaint runs only after the sequence lock is
            // released, on its own thread: tray writes wait on the main
            // thread, so holding the lock across them could deadlock
            // against a main-thread caller waiting on this lock (see
            // `reconcile_tun_with_core`).
            let app = self.app.clone();
            std::thread::spawn(move || {
                crate::core_manager::core::tun_manager::refresh_tray_after_reconcile(&app);
            });
        }

        Ok(ApplyStatus {
            files_saved: true,
            hot_reload_success,
            message: match http_status_code {
                Some(code) if hot_reload_success => {
                    format!("Config applied and reloaded (HTTP {code})")
                }
                Some(code) if crate::network_coordinator::is_http_success(code) => {
                    format!("Config saved; reload confirmation remains unconfirmed (HTTP {code})")
                }
                Some(code) => {
                    format!("Core rejected reload with HTTP {code}. Restart core to apply.")
                }
None => "Config saved. Failed to apply via core REST API (connection or response error). Restart core to apply."
.to_owned(),
            },
            restarted: false,
        })
    }

    fn get_prism_workspace(&self) -> Result<std::path::PathBuf, String> {
        prism_data_dir(&self.app)
    }

    fn notify(&self, event: PrismEvent) {
        crate::backend_event::emit_to_main(&self.app, "prism-event", event);
    }

    // -- Optional methods (override defaults) --------------------------------

    fn read_raw_profile(&self, profile_id: &str) -> Result<String, String> {
        // H-5: Sanitize profile_id to prevent path traversal
        let safe_id = sanitize_filename(profile_id)?;
        let paths = ensure_app_storage(&self.app)?;
        let profile_path = paths.profiles_dir.join(&safe_id);
        validate_path_within_dir(&profile_path, &paths.profiles_dir).map_err(|e| e.to_string())?;
        let metadata = std::fs::metadata(&profile_path)
            .map_err(|e| format!("Failed to read profile '{safe_id}': {e}"))?;
        if metadata.len() > MAX_RESPONSE_SIZE as u64 {
            return Err(format!(
                "Profile '{safe_id}' exceeds maximum size of {MAX_RESPONSE_SIZE} bytes"
            ));
        }
        // Use read_profile_file to auto-decrypt encrypted profiles (encrypt_configs)
        // Without this, encrypted YAML is parsed as a plain string,
        // causing "No 'rules' section found in profile" when extracting rules.
        read_profile_file(&profile_path)
            .map_err(|e| format!("Failed to read profile '{safe_id}': {e}"))
    }

    fn list_profiles(&self) -> Result<Vec<ProfileInfo>, String> {
        let paths = ensure_app_storage(&self.app)?;
        let current = {
            let state = self.app.state::<MihomoState>();
            state
                .0
                .lock()
                .ok()
                .and_then(|lock| lock.last_config_path().map(String::from))
                .unwrap_or_default()
        };

        let entries = std::fs::read_dir(&paths.profiles_dir)
            .map_err(|e| format!("Failed to read profiles dir: {e}"))?;

        let mut profiles = Vec::new();
        // Resolve the selected name to the stored entry: on a
        // case-insensitive volume the selection may differ in case
        // from the file on disk (`work.yaml` selects `Work.YAML`),
        // and a plain string comparison would mark it as not current.
        // On a case-sensitive volume the two spellings are distinct
        // files, and the resolver prefers the exact match, so they
        // are not conflated.
        let current_entry = crate::core_manager::core::config_manager::actual_entry_name(
            &paths.profiles_dir,
            &current,
        );
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            // Directories are not profiles, even when they carry a
            // YAML extension.
            let lower = name.to_lowercase();
            let is_yaml =
                entry.path().is_file() && (lower.ends_with(".yaml") || lower.ends_with(".yml"));
            if is_yaml {
                let is_current = name == current_entry;
                profiles.push(ProfileInfo {
                    id: name.clone(),
                    name,
                    profile_type: "local".to_owned(),
                    is_current,
                });
            }
        }

        Ok(profiles)
    }

    fn get_core_info(&self) -> Result<CoreInfo, String> {
        // One snapshot, so `is_running` and the connection details describe the
        // same core instance. The TUN-mode check runs after the lock is released.
        let state = self.app.state::<MihomoState>();
        let lock = lock_critical(&state.0, BackendModule::Core, codes::CORE_LOCK_FAILED)?;
        let started = lock.started_at().is_some();
        let has_process = lock.process().is_some();
        let last_port = lock.last_port();
        let api_secret = lock.last_secret().to_owned();
        drop(lock);
        let is_running = crate::core_manager::core::subscription::core_running_from(
            started,
            has_process,
            last_port.is_some(),
        );
        Ok(CoreInfo {
            version: String::from("unknown"), // async get_core_version unavailable in sync trait
            api_port: last_port.unwrap_or(9090),
            api_secret,
            is_running,
        })
    }

    fn get_current_profile(&self) -> Option<String> {
        let state = self.app.state::<MihomoState>();
        let path = lock_best_effort(&state.0).last_config_path()?.to_owned();
        let stem = std::path::Path::new(&path)
            .file_stem()
            .and_then(|s| s.to_str())
            .map(String::from);
        stem
    }

    fn get_variables(&self) -> std::collections::HashMap<String, String> {
        let mut vars = std::collections::HashMap::new();

        // Read the final merged config (run_config.yaml) to extract proxy-group names.
        // This allows {{proxy|DIRECT}} in .prism.yaml files to resolve to the actual
        // proxy group name from the current subscription.
        let paths = match ensure_app_storage(&self.app) {
            Ok(p) => p,
            Err(_) => return vars,
        };
        let run_config = paths.core_dir.join("run_config.yaml");
        let content = match std::fs::read_to_string(&run_config) {
            Ok(c) => c,
            Err(_) => return vars,
        };

        // Parse just enough to get proxy-groups[].name
        if let Ok(config) = serde_yaml::from_str::<serde_yaml::Value>(&content) {
            if let Some(groups) = config.get("proxy-groups").and_then(|g| g.as_sequence()) {
                // Collect all non-special proxy group names
                let names: Vec<String> = groups
                    .iter()
                    // Zephyr's hidden download-test group is never a routing
                    // target; a profile's own group of that name is.
                    .filter(|g| !crate::speed_test::is_injected_group(g))
                    .filter_map(|g| g.get("name").and_then(|n| n.as_str()).map(String::from))
                    .filter(|n| {
                        // Skip internal/special groups
                        !matches!(n.as_str(), "GLOBAL" | "DIRECT" | "REJECT" | "PASS")
                    })
                    .collect();

                // Provide "proxy" = first usable proxy group name (typically the main selector)
                if let Some(first) = names.first() {
                    vars.insert("proxy".to_owned(), first.clone());
                }

                // Also provide each group name as a variable (identity mapping)
                // so users can reference specific groups.
                for name in &names {
                    vars.insert(name.clone(), name.clone());
                }
                // Debug: log resolved variables for diagnosing cross-subscription rule errors
                let proxy_val = vars.get("proxy").map(String::as_str).unwrap_or("<none>");
                emit_info!(
                    Prism,
                    PRISM_SCRIPT_ERROR,
                    "get_variables: proxy={proxy_val}, groups={names:?}"
                );
            }
        }

        vars
    }

    fn validate_config(&self, config: &str) -> Result<bool, String> {
        let paths = ensure_app_storage(&self.app)?;
        let tmp_path = paths.core_dir.join("_prism_validate.yaml");
        write_file_secure(&tmp_path, config)?;

        let exe = crate::core_manager::get_core_exe_path(&self.app)?;
        let mut cmd = std::process::Command::new(&exe);
        #[cfg(target_os = "windows")]
        {
            use std::os::windows::process::CommandExt as _;
            cmd.creation_flags(crate::core_manager::CREATE_NO_WINDOW);
        }
        let output = cmd
            .args(["-t", "-f"])
            .arg(&tmp_path)
            .output()
            .map_err(|e| format!("Failed to run validation: {e}"))?;

        let _ = std::fs::remove_file(&tmp_path);
        Ok(output.status.success())
    }

    fn get_ssid(&self) -> Option<String> {
        crate::network_coordinator::detect_ssid()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn publication_tracking_distinguishes_errors_before_and_after_the_host_write() {
        let guard = HttpStatusGuard::enter();
        assert!(!guard.published());
        CURRENT_APPLY_PUBLISHED.with(|published| published.set(true));
        assert!(guard.published());
        drop(guard);
        let next = HttpStatusGuard::enter();
        assert!(!next.published());
    }

    #[test]
    fn identical_rule_bytes_do_not_authorize_a_different_alias_target() {
        let content = "rules: ['MATCH,DIRECT']";
        let source = RuleSourceSnapshot {
            digest: Sha256::digest(content.as_bytes()).into(),
            target: std::path::PathBuf::from("first.prism.yaml"),
        };
        assert!(source.matches(content, std::path::Path::new("first.prism.yaml")));
        assert!(!source.matches(content, std::path::Path::new("second.prism.yaml")));
    }

    #[test]
    fn confirmed_append_output_does_not_require_compiler_attribution() {
        let _config = crate::prism::pipeline::RUN_CONFIG_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let was_output = RULE_OUTPUT_CONFIRMED.load(std::sync::atomic::Ordering::SeqCst);
        let was_invalid = RULE_INSERT_CACHE_INVALIDATED.load(std::sync::atomic::Ordering::SeqCst);
        let was_annotations = rule_annotations_confirmed();
        RULE_INSERT_CACHE_INVALIDATED.store(false, std::sync::atomic::Ordering::SeqCst);
        RULE_OUTPUT_CONFIRMED.store(true, std::sync::atomic::Ordering::SeqCst);
        set_rule_annotations_confirmed(false);
        assert!(require_current_rule_output().is_ok());
        assert!(require_current_rule_insert_cache().is_err());
        invalidate_rule_insert_cache();
        assert!(require_current_rule_output().is_err());
        RULE_INSERT_CACHE_INVALIDATED.store(was_invalid, std::sync::atomic::Ordering::SeqCst);
        RULE_OUTPUT_CONFIRMED.store(was_output, std::sync::atomic::Ordering::SeqCst);
        RULE_ANNOTATIONS_CONFIRMED.store(was_annotations, std::sync::atomic::Ordering::SeqCst);
    }

    #[test]
    fn combined_rebuild_confirmation_tracks_exact_core_revision() {
        let _config = crate::prism::pipeline::RUN_CONFIG_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let was_annotations = rule_annotations_confirmed();
        let was_rev = CONFIRMED_COMBINED_REBUILD_CORE_REV.load(std::sync::atomic::Ordering::SeqCst);

        clear_combined_rebuild_confirmed();
        set_rule_annotations_confirmed(true);
        assert!(!is_combined_rebuild_confirmed_for_core(0, false));
        assert!(!is_combined_rebuild_confirmed_for_core(7, false));

        // Zero revision is ignored so cold-start before any core starts never matches.
        let gen1 = current_prism_input_generation();
        assert!(!mark_combined_rebuild_confirmed_if_unchanged(0, gen1, None));
        assert!(!is_combined_rebuild_confirmed_for_core(0, false));

        assert!(mark_combined_rebuild_confirmed_if_unchanged(7, gen1, None));
        assert!(is_combined_rebuild_confirmed_for_core(7, false));
        // Unconfirmed reload or restarted core (different revision) must force rebuild.
        assert!(!is_combined_rebuild_confirmed_for_core(7, true));
        assert!(!is_combined_rebuild_confirmed_for_core(8, false));

        // Invalidated rule annotations (e.g. direct config edit) must force rebuild.
        set_rule_annotations_confirmed(false);
        assert!(!is_combined_rebuild_confirmed_for_core(7, false));

        set_rule_annotations_confirmed(true);
        let gen2 = current_prism_input_generation();
        assert!(mark_combined_rebuild_confirmed_if_unchanged(7, gen2, None));
        assert!(is_combined_rebuild_confirmed_for_core(7, false));
        // Rule-file / config writes call `invalidate_rule_insert_cache()` and
        // must clear combined-rebuild confirmation AND advance input generation.
        let was_output = RULE_OUTPUT_CONFIRMED.load(std::sync::atomic::Ordering::SeqCst);
        let was_invalid = RULE_INSERT_CACHE_INVALIDATED.load(std::sync::atomic::Ordering::SeqCst);
        invalidate_rule_insert_cache();
        assert!(!is_combined_rebuild_confirmed_for_core(7, false));
        // A stale rebuild that captured `gen2` before the concurrent mutation must
        // NOT re-confirm the combined rebuild.
        assert!(!mark_combined_rebuild_confirmed_if_unchanged(7, gen2, None));
        assert!(!is_combined_rebuild_confirmed_for_core(7, false));

        // Internal candidate preparation (`invalidate_rule_insert_cache_only`) must
        // NOT advance input generation so the active rebuild can still confirm.
        let gen3 = current_prism_input_generation();
        invalidate_rule_insert_cache_only();
        assert_eq!(current_prism_input_generation(), gen3);
        assert!(mark_combined_rebuild_confirmed_if_unchanged(7, gen3, None));
        assert!(is_combined_rebuild_confirmed_for_core(7, false));

        RULE_INSERT_CACHE_INVALIDATED.store(was_invalid, std::sync::atomic::Ordering::SeqCst);
        RULE_OUTPUT_CONFIRMED.store(was_output, std::sync::atomic::Ordering::SeqCst);

        clear_combined_rebuild_confirmed();
        assert!(!is_combined_rebuild_confirmed_for_core(7, false));

        CONFIRMED_COMBINED_REBUILD_CORE_REV.store(was_rev, std::sync::atomic::Ordering::SeqCst);
        RULE_ANNOTATIONS_CONFIRMED.store(was_annotations, std::sync::atomic::Ordering::SeqCst);
    }

    #[test]
    fn effective_rules_compare_plain_tagged_and_inherited_keys() {
        let plain = runtime_rules("rules: ['MATCH,DIRECT']\n").unwrap();
        let tagged = runtime_rules("!custom rules: ['MATCH,DIRECT']\n").unwrap();
        let inherited = runtime_rules("<<: {rules: ['MATCH,DIRECT']}\n").unwrap();
        assert_eq!(plain, tagged);
        assert_eq!(plain, inherited);
        assert_ne!(
            plain,
            runtime_rules("!custom rules: ['MATCH,REJECT']\n").unwrap()
        );
    }

    #[test]
    fn effective_rules_preserve_nested_merge_precedence() {
        let direct = runtime_rules("rules: ['MATCH,DIRECT']\n").unwrap();
        let nested =
            runtime_rules("<<: [{<<: {rules: ['MATCH,DIRECT']}}, {rules: ['MATCH,REJECT']}]\n")
                .unwrap();
        assert_eq!(nested, direct);
        let tagged = runtime_rules("<<: !custom {rules: ['MATCH,DIRECT']}\n").unwrap();
        assert_eq!(tagged, direct);
        let explicit =
            runtime_rules("<<: {rules: ['MATCH,REJECT']}\nrules: ['MATCH,DIRECT']\n").unwrap();
        assert_eq!(explicit, direct);
    }

    #[test]
    fn reload_confirmation_requires_a_complete_http_status_line() {
        let oversized = format!(
            "HTTP/1.1 204 {}\r\n",
            "x".repeat(ZephyrPrismHost::MAX_HTTP_STATUS_LINE)
        );
        assert_eq!(
            ZephyrPrismHost::parse_http_status(oversized.as_bytes()),
            None
        );
        assert_eq!(
            ZephyrPrismHost::parse_http_status(b"HTTP/1.1 204 No Content\r\n\r\n"),
            Some(204)
        );
        for response in [
            "HTTP/1.1 204",
            "HTTP/1.1 204 No Content\r",
            "HTTP/1.1 204 No Content\n",
            "HTTP/nonsense 204 No Content\r\n",
            "HTTP/1.1 0204 No Content\r\n",
            "HTTP/1.1 204 No Content\nX-Test: value\r\n",
            "HTTP/1.1 204 No Content\rX-Test: value\r\n",
        ] {
            assert_eq!(
                ZephyrPrismHost::parse_http_status(response.as_bytes()),
                None
            );
        }
    }

    fn file_provider_yaml(path: &str) -> serde_yaml::Value {
        serde_yaml::from_str(&format!("type: file\npath: {path}\ninterval: 3600\n")).unwrap()
    }

    fn providers_yaml(provider: serde_yaml::Value) -> serde_yaml::Value {
        let mut top = serde_yaml::Mapping::new();
        let mut providers = serde_yaml::Mapping::new();
        providers.insert(serde_yaml::Value::String("local".to_owned()), provider);
        top.insert(
            serde_yaml::Value::String("proxy-providers".to_owned()),
            serde_yaml::Value::Mapping(providers),
        );
        serde_yaml::Value::Mapping(top)
    }

    #[test]
    fn restore_unchanged_provider_paths_yaml_restores_untouched_path() {
        let before = providers_yaml(file_provider_yaml("/profiles/local.yaml"));
        let modified = before.clone();
        let mut stripped = modified.clone();
        stripped
            .as_mapping_mut()
            .unwrap()
            .get_mut(serde_yaml::Value::String("proxy-providers".to_owned()))
            .unwrap()
            .as_mapping_mut()
            .unwrap()
            .get_mut(serde_yaml::Value::String("local".to_owned()))
            .unwrap()
            .as_mapping_mut()
            .unwrap()
            .remove(serde_yaml::Value::String("path".to_owned()));
        restore_unchanged_provider_paths_yaml(&mut stripped, &modified, &before);
        let path = stripped
            .as_mapping()
            .unwrap()
            .get(serde_yaml::Value::String("proxy-providers".to_owned()))
            .unwrap()
            .as_mapping()
            .unwrap()
            .get(serde_yaml::Value::String("local".to_owned()))
            .unwrap()
            .as_mapping()
            .unwrap()
            .get(serde_yaml::Value::String("path".to_owned()))
            .unwrap();
        assert_eq!(path.as_str(), Some("/profiles/local.yaml"));
    }

    #[test]
    fn restore_unchanged_provider_paths_yaml_restores_path_under_tagged_root() {
        // A tagged mapping root wraps the real node: the sanitizer
        // looks through the tag and strips the path, so the restore
        // must look through it too — otherwise the section lookups
        // return None and the path is lost from the written config.
        let before: serde_yaml::Value = serde_yaml::from_str(
            "!custom\nproxy-providers:\n  local:\n    type: file\n    path: /profiles/local.yaml\n    interval: 3600\n",
        )
        .unwrap();
        assert!(matches!(before, serde_yaml::Value::Tagged(_)));
        let modified = before.clone();
        let mut stripped: serde_yaml::Value = serde_yaml::from_str(
            "!custom\nproxy-providers:\n  local:\n    type: file\n    interval: 3600\n",
        )
        .unwrap();
        restore_unchanged_provider_paths_yaml(&mut stripped, &modified, &before);
        let path = untagged(&stripped)
            .as_mapping()
            .unwrap()
            .get(serde_yaml::Value::String("proxy-providers".to_owned()))
            .unwrap()
            .as_mapping()
            .unwrap()
            .get(serde_yaml::Value::String("local".to_owned()))
            .unwrap()
            .as_mapping()
            .unwrap()
            .get(serde_yaml::Value::String("path".to_owned()))
            .unwrap();
        assert_eq!(path.as_str(), Some("/profiles/local.yaml"));
    }

    #[test]
    fn restore_unchanged_provider_paths_yaml_restores_path_under_tagged_provider() {
        // Same tag transparency one level down: a tagged provider
        // value is stripped by the sanitizer too, so the restore
        // must look through it — otherwise `as_mapping_mut` returns
        // None and the path is lost from the written config.
        let before: serde_yaml::Value = serde_yaml::from_str(
            "proxy-providers:\n  local: !custom\n    type: file\n    path: /profiles/local.yaml\n    interval: 3600\n",
        )
        .unwrap();
        let provider = before
            .as_mapping()
            .unwrap()
            .get(serde_yaml::Value::String("proxy-providers".to_owned()))
            .unwrap()
            .as_mapping()
            .unwrap()
            .get(serde_yaml::Value::String("local".to_owned()))
            .unwrap();
        assert!(matches!(provider, serde_yaml::Value::Tagged(_)));
        let modified = before.clone();
        let mut stripped: serde_yaml::Value = serde_yaml::from_str(
            "proxy-providers:\n  local: !custom\n    type: file\n    interval: 3600\n",
        )
        .unwrap();
        restore_unchanged_provider_paths_yaml(&mut stripped, &modified, &before);
        let provider = untagged(&stripped)
            .as_mapping()
            .unwrap()
            .get(serde_yaml::Value::String("proxy-providers".to_owned()))
            .unwrap()
            .as_mapping()
            .unwrap()
            .get(serde_yaml::Value::String("local".to_owned()))
            .unwrap();
        let path = untagged(provider)
            .as_mapping()
            .unwrap()
            .get(serde_yaml::Value::String("path".to_owned()))
            .unwrap();
        assert_eq!(path.as_str(), Some("/profiles/local.yaml"));
    }

    #[test]
    fn restore_unchanged_provider_paths_yaml_restores_path_under_tagged_section() {
        // And one level up: a tagged section value is stripped the
        // same way, so the section lookup must look through it too.
        let before: serde_yaml::Value = serde_yaml::from_str(
            "proxy-providers: !custom\n  local:\n    type: file\n    path: /profiles/local.yaml\n    interval: 3600\n",
        )
        .unwrap();
        let section = before
            .as_mapping()
            .unwrap()
            .get(serde_yaml::Value::String("proxy-providers".to_owned()))
            .unwrap();
        assert!(matches!(section, serde_yaml::Value::Tagged(_)));
        let modified = before.clone();
        let mut stripped: serde_yaml::Value = serde_yaml::from_str(
            "proxy-providers: !custom\n  local:\n    type: file\n    interval: 3600\n",
        )
        .unwrap();
        restore_unchanged_provider_paths_yaml(&mut stripped, &modified, &before);
        let section = untagged(&stripped)
            .as_mapping()
            .unwrap()
            .get(serde_yaml::Value::String("proxy-providers".to_owned()))
            .unwrap();
        let path = untagged(section)
            .as_mapping()
            .unwrap()
            .get(serde_yaml::Value::String("local".to_owned()))
            .unwrap()
            .as_mapping()
            .unwrap()
            .get(serde_yaml::Value::String("path".to_owned()))
            .unwrap();
        assert_eq!(path.as_str(), Some("/profiles/local.yaml"));
    }

    #[test]
    fn restore_unchanged_provider_paths_yaml_ignores_script_added_path() {
        let before = providers_yaml(
            serde_yaml::from_str(
                "type: http\nurl: https://example.com/list.yaml\ninterval: 3600\n",
            )
            .unwrap(),
        );
        let mut modified = before.clone();
        modified
            .as_mapping_mut()
            .unwrap()
            .get_mut(serde_yaml::Value::String("proxy-providers".to_owned()))
            .unwrap()
            .as_mapping_mut()
            .unwrap()
            .get_mut(serde_yaml::Value::String("local".to_owned()))
            .unwrap()
            .as_mapping_mut()
            .unwrap()
            .insert(
                serde_yaml::Value::String("path".to_owned()),
                serde_yaml::Value::String("/tmp/evil.yaml".to_owned()),
            );
        let mut stripped = modified.clone();
        stripped
            .as_mapping_mut()
            .unwrap()
            .get_mut(serde_yaml::Value::String("proxy-providers".to_owned()))
            .unwrap()
            .as_mapping_mut()
            .unwrap()
            .get_mut(serde_yaml::Value::String("local".to_owned()))
            .unwrap()
            .as_mapping_mut()
            .unwrap()
            .remove(serde_yaml::Value::String("path".to_owned()));
        restore_unchanged_provider_paths_yaml(&mut stripped, &modified, &before);
        assert!(stripped
            .as_mapping()
            .unwrap()
            .get(serde_yaml::Value::String("proxy-providers".to_owned()))
            .unwrap()
            .as_mapping()
            .unwrap()
            .get(serde_yaml::Value::String("local".to_owned()))
            .unwrap()
            .as_mapping()
            .unwrap()
            .get(serde_yaml::Value::String("path".to_owned()))
            .is_none());
    }

    /// The `path` of the `local` provider in a config value, if present.
    fn provider_path_yaml(value: &serde_yaml::Value) -> Option<&str> {
        untagged(value)
            .as_mapping()
            .and_then(|m| m.get(serde_yaml::Value::String("proxy-providers".to_owned())))
            .and_then(|v| untagged(v).as_mapping())
            .and_then(|m| m.get(serde_yaml::Value::String("local".to_owned())))
            .and_then(|v| untagged(v).as_mapping())
            .and_then(|m| m.get(serde_yaml::Value::String("path".to_owned())))
            .and_then(serde_yaml::Value::as_str)
    }

    #[test]
    fn restore_unchanged_provider_paths_yaml_restores_path_when_only_interval_changed() {
        // The script changed the interval but left `path` alone: the
        // old whole-provider comparison dropped the path.
        let before = providers_yaml(file_provider_yaml("/profiles/local.yaml"));
        let mut modified = before.clone();
        modified
            .as_mapping_mut()
            .unwrap()
            .get_mut(serde_yaml::Value::String("proxy-providers".to_owned()))
            .unwrap()
            .as_mapping_mut()
            .unwrap()
            .get_mut(serde_yaml::Value::String("local".to_owned()))
            .unwrap()
            .as_mapping_mut()
            .unwrap()
            .insert(
                serde_yaml::Value::String("interval".to_owned()),
                serde_yaml::Value::Number(7200.into()),
            );
        let mut stripped = modified.clone();
        stripped
            .as_mapping_mut()
            .unwrap()
            .get_mut(serde_yaml::Value::String("proxy-providers".to_owned()))
            .unwrap()
            .as_mapping_mut()
            .unwrap()
            .get_mut(serde_yaml::Value::String("local".to_owned()))
            .unwrap()
            .as_mapping_mut()
            .unwrap()
            .remove(serde_yaml::Value::String("path".to_owned()));
        restore_unchanged_provider_paths_yaml(&mut stripped, &modified, &before);
        assert_eq!(provider_path_yaml(&stripped), Some("/profiles/local.yaml"));
    }

    #[test]
    fn restore_unchanged_provider_paths_yaml_does_not_restore_path_when_type_changes_to_http() {
        // A script that turns a file provider into an http provider
        // leaves `path` untouched, but the old path is a different
        // path now: an http provider downloads into it, so restoring
        // it would let the next fetch overwrite the local file.
        let before = providers_yaml(file_provider_yaml("/profiles/local.yaml"));
        let mut modified = before.clone();
        let local = modified
            .as_mapping_mut()
            .unwrap()
            .get_mut(serde_yaml::Value::String("proxy-providers".to_owned()))
            .unwrap()
            .as_mapping_mut()
            .unwrap()
            .get_mut(serde_yaml::Value::String("local".to_owned()))
            .unwrap()
            .as_mapping_mut()
            .unwrap();
        local.insert(
            serde_yaml::Value::String("type".to_owned()),
            serde_yaml::Value::String("http".to_owned()),
        );
        local.insert(
            serde_yaml::Value::String("url".to_owned()),
            serde_yaml::Value::String("https://example.invalid/list.yaml".to_owned()),
        );
        let mut stripped = modified.clone();
        stripped
            .as_mapping_mut()
            .unwrap()
            .get_mut(serde_yaml::Value::String("proxy-providers".to_owned()))
            .unwrap()
            .as_mapping_mut()
            .unwrap()
            .get_mut(serde_yaml::Value::String("local".to_owned()))
            .unwrap()
            .as_mapping_mut()
            .unwrap()
            .remove(serde_yaml::Value::String("path".to_owned()));
        restore_unchanged_provider_paths_yaml(&mut stripped, &modified, &before);
        assert_eq!(provider_path_yaml(&stripped), None);
    }

    #[test]
    fn restore_unchanged_provider_paths_yaml_restores_path_when_http_type_unchanged() {
        // An http provider whose type did not change keeps its cache
        // path: the gate only blocks a type change, not http providers.
        let provider: serde_yaml::Value = serde_yaml::from_str(
            "type: http\nurl: https://example.invalid/list.yaml\npath: /profiles/cache.yaml\ninterval: 3600\n",
        )
        .unwrap();
        let before = providers_yaml(provider);
        let mut modified = before.clone();
        modified
            .as_mapping_mut()
            .unwrap()
            .get_mut(serde_yaml::Value::String("proxy-providers".to_owned()))
            .unwrap()
            .as_mapping_mut()
            .unwrap()
            .get_mut(serde_yaml::Value::String("local".to_owned()))
            .unwrap()
            .as_mapping_mut()
            .unwrap()
            .insert(
                serde_yaml::Value::String("interval".to_owned()),
                serde_yaml::Value::Number(7200.into()),
            );
        let mut stripped = modified.clone();
        stripped
            .as_mapping_mut()
            .unwrap()
            .get_mut(serde_yaml::Value::String("proxy-providers".to_owned()))
            .unwrap()
            .as_mapping_mut()
            .unwrap()
            .get_mut(serde_yaml::Value::String("local".to_owned()))
            .unwrap()
            .as_mapping_mut()
            .unwrap()
            .remove(serde_yaml::Value::String("path".to_owned()));
        restore_unchanged_provider_paths_yaml(&mut stripped, &modified, &before);
        assert_eq!(provider_path_yaml(&stripped), Some("/profiles/cache.yaml"));
    }

    #[test]
    fn restore_unchanged_provider_paths_yaml_restores_merged_path() {
        // The path is inherited through `<<`: the sanitizer strips it
        // out of the merge source, so the restore must find it there.
        let before: serde_yaml::Value = serde_yaml::from_str(
            "proxy-providers:\n  local:\n    type: file\n    <<:\n      path: /profiles/local.yaml\n    interval: 3600\n",
        )
        .unwrap();
        let modified = before.clone();
        let mut stripped: serde_yaml::Value = serde_yaml::from_str(
            "proxy-providers:\n  local:\n    type: file\n    <<: {}\n    interval: 3600\n",
        )
        .unwrap();
        restore_unchanged_provider_paths_yaml(&mut stripped, &modified, &before);
        assert_eq!(provider_path_yaml(&stripped), Some("/profiles/local.yaml"));
    }

    #[test]
    fn restore_unchanged_provider_paths_yaml_restores_root_merged_section() {
        // The whole `proxy-providers` section lives in a root `<<`
        // merge source: a direct-key section lookup never sees it, so
        // the untouched path would stay stripped. The restore must find
        // the section through the merge and write the path back into
        // the merge source — not flat at the root.
        let before: serde_yaml::Value = serde_yaml::from_str(
            "<<:\n  proxy-providers:\n    local:\n      type: file\n      path: /profiles/local.yaml\n      interval: 3600\n",
        )
        .unwrap();
        let modified = before.clone();
        let mut stripped: serde_yaml::Value = serde_yaml::from_str(
            "<<:\n  proxy-providers:\n    local:\n      type: file\n      interval: 3600\n",
        )
        .unwrap();
        restore_unchanged_provider_paths_yaml(&mut stripped, &modified, &before);
        let merged = zephyr_core::config::sanitizer::merged_mapping_get(
            untagged(&stripped).as_mapping().unwrap(),
            "proxy-providers",
            0,
        )
        .and_then(|v| untagged(v).as_mapping())
        .and_then(|m| m.get(serde_yaml::Value::String("local".to_owned())))
        .and_then(|v| untagged(v).as_mapping())
        .and_then(|m| m.get(serde_yaml::Value::String("path".to_owned())))
        .and_then(serde_yaml::Value::as_str);
        assert_eq!(merged, Some("/profiles/local.yaml"));
        // No flat section at the root: the path went back into the merge
        // source, where the strip removed it from.
        assert!(untagged(&stripped)
            .as_mapping()
            .unwrap()
            .get(serde_yaml::Value::String("proxy-providers".to_owned()))
            .is_none());
    }

    #[test]
    fn restore_unchanged_provider_paths_yaml_restores_provider_in_section_merge() {
        // The provider itself lives in the section's `<<` merge source:
        // the sanitizer strips its path out of there, so a restore that
        // only iterates direct provider keys never sees it and the
        // provider would fail on the next hot reload. The restore must
        // enumerate effective providers and write the path back into the
        // merge source — not flat at the section level.
        let before: serde_yaml::Value = serde_yaml::from_str(
            "proxy-providers:\n  <<:\n    inherited:\n      type: file\n      path: /profiles/inherited.yaml\n      interval: 3600\n  direct:\n    type: file\n    path: /profiles/direct.yaml\n    interval: 3600\n",
        )
        .unwrap();
        let modified = before.clone();
        let mut stripped: serde_yaml::Value = serde_yaml::from_str(
            "proxy-providers:\n  <<:\n    inherited:\n      type: file\n      interval: 3600\n  direct:\n    type: file\n    interval: 3600\n",
        )
        .unwrap();
        restore_unchanged_provider_paths_yaml(&mut stripped, &modified, &before);
        // The inherited provider's path went back into the merge source.
        let merged = zephyr_core::config::sanitizer::merged_mapping_get(
            untagged(&stripped).as_mapping().unwrap(),
            "proxy-providers",
            0,
        )
        .and_then(|v| untagged(v).as_mapping())
        .and_then(|m| zephyr_core::config::sanitizer::merged_mapping_get(m, "inherited", 0))
        .and_then(|v| untagged(v).as_mapping())
        .and_then(|m| m.get(serde_yaml::Value::String("path".to_owned())))
        .and_then(serde_yaml::Value::as_str);
        assert_eq!(merged, Some("/profiles/inherited.yaml"));
        // No flat copy of the inherited provider at the section level,
        // and the direct provider is restored too.
        let section = zephyr_core::config::sanitizer::merged_mapping_get(
            untagged(&stripped).as_mapping().unwrap(),
            "proxy-providers",
            0,
        )
        .and_then(|v| untagged(v).as_mapping())
        .unwrap();
        assert!(section
            .get(serde_yaml::Value::String("inherited".to_owned()))
            .is_none());
        assert_eq!(
            section
                .get(serde_yaml::Value::String("direct".to_owned()))
                .and_then(|v| untagged(v).as_mapping())
                .and_then(|m| m.get(serde_yaml::Value::String("path".to_owned())))
                .and_then(serde_yaml::Value::as_str),
            Some("/profiles/direct.yaml")
        );
    }

    #[test]
    fn restore_unchanged_provider_paths_yaml_ignores_repointed_merged_path() {
        // The script repointed the merge source at a different path:
        // the merged value changed, so nothing is restored.
        let before: serde_yaml::Value = serde_yaml::from_str(
            "proxy-providers:\n  local:\n    type: file\n    <<:\n      path: /profiles/local.yaml\n    interval: 3600\n",
        )
        .unwrap();
        let modified: serde_yaml::Value = serde_yaml::from_str(
            "proxy-providers:\n  local:\n    type: file\n    <<:\n      path: /profiles/other.yaml\n    interval: 3600\n",
        )
        .unwrap();
        let mut stripped: serde_yaml::Value = serde_yaml::from_str(
            "proxy-providers:\n  local:\n    type: file\n    <<: {}\n    interval: 3600\n",
        )
        .unwrap();
        restore_unchanged_provider_paths_yaml(&mut stripped, &modified, &before);
        assert_eq!(provider_path_yaml(&stripped), None);
    }

    #[test]
    fn collect_override_input_digests_ignores_execution_log_json() {
        let dir = std::env::temp_dir().join(format!(
            "zephyr-override-digest-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("ov1.js"), b"function main(c) { return c; }").unwrap();
        std::fs::write(dir.join("meta.json"), b"{\"items\":[]}").unwrap();
        std::fs::write(
            dir.join("ov1.log.json"),
            b"{\"executed_at\":\"2026-01-01T00:00:00Z\"}",
        )
        .unwrap();

        let mut before = BTreeMap::new();
        assert!(collect_override_input_digests(&dir, true, &mut before).is_some());
        assert!(before.contains_key("ov1.js"));
        assert!(before.contains_key("meta.json"));
        assert!(!before.contains_key("ov1.log.json"));

        // Rewriting `{id}.log.json` after rebuild must not alter the snapshot.
        std::fs::write(
            dir.join("ov1.log.json"),
            b"{\"executed_at\":\"2026-12-03T06:00:00Z\"}",
        )
        .unwrap();
        let mut after = BTreeMap::new();
        assert!(collect_override_input_digests(&dir, true, &mut after).is_some());
        assert_eq!(before, after);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
