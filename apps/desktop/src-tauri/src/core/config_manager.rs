use crate::core_manager::CoreState;
use crate::kernel::prepared::{catalog, Previews};
use crate::{persist_settings, SettingsState};
use std::fs::{self, File};
use tauri::{AppHandle, Manager as _};
use tauri_plugin_dialog::DialogExt as _;

use super::core_process::ensure_app_storage;
use super::crypto::{
    cleanup_metadata_cache, load_metadata, lock_metadata, metadata_for_config, read_profile_file,
    save_profile_file,
};
use super::secure_io::write_file_secure;
use super::ConfigInfo;
use zephyr_core::config::sanitizer::{sanitize_config_file_name, validate_path_within_dir};
use zephyr_kernel::KernelSelection;

/// Common validation for config update commands.
/// Returns sanitized name and app paths if valid.
fn validate_config_for_update(
    app: &AppHandle,
    name: &str,
) -> Result<(super::AppPaths, String), String> {
    let safe_name = sanitize_config_file_name(name.to_owned()).map_err(|e| e.to_string())?;
    if safe_name == "run_config.yaml" {
        return Err("Cannot modify the active temp config".to_owned());
    }
    let paths = ensure_app_storage(app)?;
    let config_path = paths.profiles_dir.join(&safe_name);
    if !config_path.exists() {
        return Err(format!("Config not found: {safe_name}"));
    }
    Ok((paths, safe_name))
}

/// Mask URL for safe display in UI — delegates to [`zephyr_core`].
#[must_use]
pub fn mask_url(url: &str) -> String {
    zephyr_core::config::merge::mask_url(url.to_owned())
}

#[tauri::command]
pub async fn list_configs(app: AppHandle) -> Result<Vec<ConfigInfo>, String> {
    // The directory scan, the metadata lock and file reads all block: keep
    // them off the async workers.
    tokio::task::spawn_blocking(move || list_configs_blocking(&app))
        .await
        .map_err(|e| format!("Failed to list configs: {e}"))?
}

fn list_configs_blocking(app: &AppHandle) -> Result<Vec<ConfigInfo>, String> {
    let paths = ensure_app_storage(app)?;

    // Clean up stale metadata entries
    cleanup_metadata_cache(&paths);
    let settings = app
        .state::<SettingsState>()
        .0
        .lock()
        .map_err(|_lock| "KERNEL_PREFERENCE_BUSY")?
        .clone();
    let mut rows = list_profiles(&paths, settings.kernel);
    let Some(previews) = app.try_state::<Previews>() else {
        return Ok(rows);
    };
    if !previews.catalog.empty() {
        if let Some(snapshot) = catalog::Snapshot::capture(app, &settings) {
            for row in &mut rows {
                if !row.metadata_unavailable {
                    row.kernel_evidence = snapshot.report(
                        &previews.catalog,
                        &paths.profiles_dir,
                        &row.name,
                        row.kernel,
                        &settings,
                        false,
                    );
                }
            }
        }
    }
    Ok(rows)
}

#[derive(serde::Serialize)]
pub(crate) struct Analysis {
    name: String,
    effective_kernel: KernelSelection,
    kernel: Option<zephyr_kernel::KernelKind>,
    kernel_evidence: catalog::Report,
}

#[tauri::command]
pub(crate) async fn analyze_profile_kernels(
    window: tauri::WebviewWindow,
    app: AppHandle,
    names: Vec<String>,
) -> Result<Vec<Analysis>, &'static str> {
    let url = window.url().map_err(|_error| "unavailable")?;
    if !crate::kernel::commands::main_document(window.label(), &url)
        || names.is_empty()
        || names.len() > 12
    {
        return Err("denied");
    }
    tokio::task::spawn_blocking(move || analyze_batch(&app, names))
        .await
        .map_err(|_worker| "unavailable")?
}

fn analyze_batch(app: &AppHandle, names: Vec<String>) -> Result<Vec<Analysis>, &'static str> {
    let previews = app.state::<Previews>();
    let _worker = previews.catalog.worker.try_lock().map_err(|_busy| "busy")?;
    let paths = ensure_app_storage(app).map_err(|_storage| "unavailable")?;
    let settings = app
        .state::<SettingsState>()
        .0
        .lock()
        .map_err(|_lock| "busy")?
        .clone();
    let Some(snapshot) = catalog::Snapshot::capture(app, &settings) else {
        return Ok(Vec::new());
    };
    let metadata = {
        let _metadata = lock_metadata();
        super::crypto::ListingMetadata::read(&paths).ok_or("unavailable")?
    };
    let mut output = Vec::new();
    for name in names {
        if !sanitize_config_file_name(name.clone()).is_ok_and(|clean| clean == name)
            || is_reserved_config_name(&name)
            || actual_entry_name(&paths.profiles_dir, &name) != name
        {
            continue;
        }
        let Some(record) = metadata.lookup(&paths.profiles_dir, &name) else {
            continue;
        };
        let kernel = record.and_then(|item| item.kernel);
        if let Some(kernel_evidence) = snapshot.report(
            &previews.catalog,
            &paths.profiles_dir,
            &name,
            kernel,
            &settings,
            true,
        ) {
            output.push(Analysis {
                name,
                kernel,
                effective_kernel: settings.kernel.for_profile(kernel),
                kernel_evidence,
            });
        }
    }
    Ok(output)
}

#[derive(Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum KernelSource {
    Default,
    Override,
    Unknown,
}

fn list_profiles(paths: &super::AppPaths, default: KernelSelection) -> Vec<ConfigInfo> {
    let mut configs = Vec::new();
    let metadata = {
        let _metadata = lock_metadata();
        super::crypto::ListingMetadata::read(paths)
    };

    let Ok(entries) = fs::read_dir(&paths.profiles_dir) else {
        return configs;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !is_profile_entry(&path) {
            continue;
        }
        let Some(name) = path.file_name().and_then(std::ffi::OsStr::to_str) else {
            continue;
        };
        if name == "run_config.yaml" {
            continue;
        }
        let record = metadata
            .as_ref()
            .and_then(|view| view.lookup(&paths.profiles_dir, name));
        let meta = record.flatten();
        let (url, sub_info) = match record {
            Some(Some(item)) => (item.url.clone(), item.sub_info.clone()),
            Some(None) => legacy_header_info(&path),
            None => (None, None),
        };
        let url_display = url.as_ref().map(|u| mask_url(u));
        let kernel = meta.and_then(|item| item.kernel);
        configs.push(ConfigInfo {
            name: name.to_owned(),
            url,
            url_display,
            sub_info,
            last_updated: meta.and_then(|item| item.last_updated),
            auto_update_interval: meta.and_then(|item| item.auto_update_interval),
            user_agent: meta.and_then(|item| item.user_agent.clone()),
            allow_private_network: meta.is_some_and(|item| item.allow_private_network),
            kernel,
            effective_kernel: record.map(|_| default.for_profile(kernel)),
            kernel_evidence: None,
            kernel_source: match record {
                None => KernelSource::Unknown,
                Some(_) if kernel.is_some() => KernelSource::Override,
                Some(_) => KernelSource::Default,
            },
            fetch_as: meta.map_or_else(super::FetchAs::default, |item| item.fetch_as),
            graft: meta.and_then(|item| item.graft),
            metadata_unavailable: record.is_none(),
        });
    }
    configs.sort_by(|a, b| a.name.cmp(&b.name));
    configs
}

// A partial listing or a stale backup cannot authorize a destructive action.
fn kernel_overrides(
    paths: &super::AppPaths,
    kind: zephyr_kernel::KernelKind,
) -> Result<Vec<String>, &'static str> {
    const UNAVAILABLE: &str = "KERNEL_PROFILE_UNAVAILABLE";
    let metadata: super::crypto::ProfilesMetadata =
        match super::crypto::read_metadata_raw(paths).map_err(|_read| UNAVAILABLE)? {
            None => return Ok(Vec::new()),
            Some((_, true)) => return Err(UNAVAILABLE),
            Some((raw, false)) => serde_json::from_value(raw).map_err(|_decode| UNAVAILABLE)?,
        };
    let mut names = Vec::new();
    for entry in fs::read_dir(&paths.profiles_dir).map_err(|_dir| UNAVAILABLE)? {
        let path = entry.map_err(|_read| UNAVAILABLE)?.path();
        path.symlink_metadata().map_err(|_stat| UNAVAILABLE)?;
        if !is_profile_entry(&path) {
            continue;
        }
        let name = path
            .file_name()
            .and_then(std::ffi::OsStr::to_str)
            .ok_or(UNAVAILABLE)?;
        if name != "run_config.yaml"
            && metadata_for_config(&metadata, &paths.profiles_dir, name)
                .is_some_and(|record| record.kernel == Some(kind))
        {
            names.push(name.to_owned());
        }
    }
    names.sort_unstable();
    Ok(names)
}

pub(crate) fn retire_profile_pin<T>(
    paths: &super::AppPaths,
    kind: zephyr_kernel::KernelKind,
    ask: impl FnOnce(&[String]) -> bool,
    retire: impl FnOnce() -> T,
) -> Result<Option<T>, &'static str> {
    let guard = lock_metadata();
    let names = kernel_overrides(paths, kind)?;
    if names.is_empty() {
        return Ok(Some(retire()));
    }
    drop(guard);
    if !ask(&names) {
        return Ok(None);
    }
    // Keep writers out through the lease check and atomic retirement only.
    let _guard = lock_metadata();
    if kernel_overrides(paths, kind)? != names {
        return Err("KERNEL_PROFILE_CHANGED");
    }
    Ok(Some(retire()))
}

/// Whether a `profiles` directory entry is a YAML profile.
///
/// Directories are not profiles, even when they carry a YAML extension. A
/// symlink counts even when its target is missing: the delete path treats a
/// dangling link as a config, and hiding it here would leave a profile the
/// user can neither see nor delete. A link to a directory still does not count
/// (same rule as the metadata cleanup).
fn is_profile_entry(path: &std::path::Path) -> bool {
    let is_file_like = path.is_file()
        || path.symlink_metadata().is_ok_and(|m| {
            m.file_type().is_symlink() && path.metadata().map_or(true, |t| t.is_file())
        });
    is_file_like
        && path
            .extension()
            .and_then(std::ffi::OsStr::to_str)
            .is_some_and(|ext| ext.eq_ignore_ascii_case("yaml") || ext.eq_ignore_ascii_case("yml"))
}

/// The subscription URL and info from the `# URL:` / `# SUB_INFO:` comments
/// older versions wrote into the first lines of a profile.
fn legacy_header_info(path: &std::path::Path) -> (Option<String>, Option<String>) {
    use std::io::{BufRead as _, BufReader};
    let mut url = None;
    let mut sub_info = None;
    if let Ok(file) = File::open(path) {
        for line in BufReader::new(file).lines().take(50).map_while(Result::ok) {
            if line.starts_with("# URL: ") {
                url = Some(line.replace("# URL: ", "").trim().to_owned());
            } else if line.starts_with("# SUB_INFO: ") {
                sub_info = Some(line.replace("# SUB_INFO: ", "").trim().to_owned());
            }
        }
    }
    (url, sub_info)
}

/// Get the full (unmasked) subscription URL for a given config name.
/// Internal use only — NOT exposed as a Tauri command to prevent URL leakage to the frontend.
pub fn get_config_url(app: &AppHandle, name: &str) -> Result<String, String> {
    // Reuse comprehensive sanitization (URL decode, path traversal check, etc.)
    let safe_name = sanitize_config_file_name(name.to_owned()).map_err(|e| e.to_string())?;

    let paths = ensure_app_storage(app)?;
    config_url_from_paths(&paths, &safe_name)
}

fn config_url_from_paths(paths: &super::AppPaths, name: &str) -> Result<String, String> {
    let metadata = load_metadata(paths);

    // Look up URL from metadata first
    if let Some(meta) = metadata_for_config(&metadata, &paths.profiles_dir, name) {
        if let Some(url) = &meta.url {
            return Ok(url.clone());
        }
    }

    // Fallback: read from file comments (legacy format)
    let path = paths.profiles_dir.join(name);
    if let Ok(file) = std::fs::File::open(&path) {
        use std::io::{BufRead as _, BufReader};
        let reader = BufReader::new(file);
        for line in reader.lines().map_while(Result::ok) {
            if line.starts_with("# URL: ") {
                return Ok(line.replace("# URL: ", "").trim().to_owned());
            }
        }
    }

    Err(format!("No subscription URL found for config: {name}"))
}

/// Update the subscription URL for an existing config in metadata.
#[tauri::command]
pub async fn update_config_url(
    app: AppHandle,
    name: String,
    new_url: String,
) -> Result<(), String> {
    // Trim whitespace before validation and storage
    let trimmed_url = new_url.trim();

    // Structural URL validation
    let parsed = url::Url::parse(trimmed_url).map_err(|e| format!("Invalid URL: {e}"))?;
    if parsed.scheme() != "http" && parsed.scheme() != "https" {
        return Err("URL must use http:// or https://".to_owned());
    }

    let url = trimmed_url.to_owned();
    tokio::task::spawn_blocking(move || {
        let _transform = crate::lock_profile_transform();
        let (paths, safe_name) = validate_config_for_update(&app, &name)?;
        let _guard = lock_metadata();
        save_subscription_url_raw(&paths, &safe_name, &url)
    })
    .await
    .map_err(|_worker| "Subscription URL save task failed".to_owned())?
}

fn save_subscription_url_raw(paths: &super::AppPaths, name: &str, url: &str) -> Result<(), String> {
    save_subscription_metadata_field_raw(
        paths,
        name,
        "url",
        serde_json::Value::String(super::crypto::obfuscate_string(url)?),
        None,
        "Subscription URL",
    )
}

/// Update the auto-update interval for a subscription.
#[tauri::command]
pub async fn update_subscription_interval(
    app: AppHandle,
    name: String,
    interval: u64,
) -> Result<(), String> {
    tokio::task::spawn_blocking(move || {
        let paths = ensure_app_storage(&app)?;
        let safe_name = sanitize_config_file_name(name).map_err(|error| error.to_string())?;
        let _transform = crate::lock_profile_transform();
        let _guard = lock_metadata();
        if safe_name == "run_config.yaml" {
            return Err("Cannot modify the active temp config".to_owned());
        }
        if !paths.profiles_dir.join(&safe_name).is_file() {
            return Err(format!("Config not found: {safe_name}"));
        }
        let fallback_url = config_url_from_paths(&paths, &safe_name).ok();
        save_subscription_interval_raw(&paths, &safe_name, interval, fallback_url.as_deref())
    })
    .await
    .map_err(|error| format!("Subscription interval save task failed: {error}"))?
}

pub(super) fn save_subscription_metadata_field_raw(
    paths: &super::AppPaths,
    name: &str,
    field: &str,
    field_value: serde_json::Value,
    fallback_url: Option<&str>,
    backup_warn_subject: &str,
) -> Result<(), String> {
    let (mut raw, recovered_backup) = read_deletion_metadata(paths)?
        .unwrap_or_else(|| (serde_json::json!({ "configs": {} }), false));
    if field == "url"
        && recovered_backup
        && paths
            .profiles_dir
            .join("metadata.json")
            .try_exists()
            .map_err(|_io| "Metadata unavailable")?
    {
        return Err("Cannot replace URL until primary metadata is repaired".to_owned());
    }
    let metadata: super::crypto::ProfilesMetadata = serde_json::from_value(raw.clone())
        .map_err(|error| format!("Failed to read typed metadata: {error}"))?;
    let entry_key = super::crypto::metadata_key_for_config(&metadata, &paths.profiles_dir, name)
        .unwrap_or(name)
        .to_owned();
    let configs = raw
        .get_mut("configs")
        .and_then(serde_json::Value::as_object_mut)
        .ok_or("Metadata configs must be an object")?;
    if !configs.contains_key(&entry_key) {
        let (legacy_url, info) = legacy_header_info(&paths.profiles_dir.join(name));
        let url = if field == "url" {
            None
        } else {
            fallback_url
                .or(legacy_url.as_deref())
                .map(super::crypto::obfuscate_string)
                .transpose()?
        };
        let sub_info = info
            .as_deref()
            .map(super::crypto::obfuscate_string)
            .transpose()?;
        configs.insert(
            entry_key.clone(),
            serde_json::json!({ "url": url, "sub_info": sub_info }),
        );
    }
    let value = configs
        .get_mut(&entry_key)
        .ok_or("Subscription metadata is missing")?;
    if value.is_array() {
        let record: super::crypto::ConfigMetadata = serde_json::from_value(value.clone())
            .map_err(|error| format!("Failed to read subscription metadata: {error}"))?;
        *value = serde_json::to_value(record).map_err(|error| error.to_string())?;
    }
    let entry = value
        .as_object_mut()
        .ok_or("Subscription metadata must be an object")?;
    if field == "url" {
        entry.remove("graft");
    }
    entry.insert(field.to_owned(), field_value);
    let content = serde_json::to_string_pretty(&raw).map_err(|error| error.to_string())?;
    super::secure_io::write_file_secure_atomic(
        &paths.profiles_dir.join("metadata.json"),
        &content,
    )?;
    match fs::remove_file(paths.profiles_dir.join("metadata.json.bak")) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            emit_warn!(
                Config,
                CONFIG_PERSIST_FAILED,
                "{backup_warn_subject} was saved, but its stale recovery backup could not be removed: {error}"
            );
        }
    }
    Ok(())
}

fn save_subscription_interval_raw(
    paths: &super::AppPaths,
    name: &str,
    interval: u64,
    fallback_url: Option<&str>,
) -> Result<(), String> {
    save_subscription_metadata_field_raw(
        paths,
        name,
        "auto_update_interval",
        serde_json::json!((interval > 0).then_some(interval)),
        fallback_url,
        "Interval",
    )
}

/// Update the per-subscription User-Agent override.
/// When `user_agent` is `None` or empty, the subscription falls back to the
/// global `subscription_user_agent` from settings.
#[tauri::command]
pub async fn update_subscription_ua(
    app: AppHandle,
    name: String,
    user_agent: Option<String>,
) -> Result<(), String> {
    let normalized = user_agent
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from);

    if let Some(ua) = normalized.as_ref() {
        if ua.len() > 512 {
            return Err("User-Agent exceeds maximum length of 512 characters".to_owned());
        }
        if !ua.chars().all(|c| c.is_ascii() && !c.is_ascii_control()) {
            return Err("User-Agent contains invalid characters".to_owned());
        }
    }

    tokio::task::spawn_blocking(move || {
        let paths = ensure_app_storage(&app)?;
        let safe_name = sanitize_config_file_name(name).map_err(|error| error.to_string())?;
        let _transform = crate::lock_profile_transform();
        let _guard = lock_metadata();
        if safe_name == "run_config.yaml" {
            return Err("Cannot modify the active temp config".to_owned());
        }
        if !paths.profiles_dir.join(&safe_name).is_file() {
            return Err(format!("Config not found: {safe_name}"));
        }
        let fallback_url = config_url_from_paths(&paths, &safe_name).ok();
        save_subscription_metadata_field_raw(
            &paths,
            &safe_name,
            "user_agent",
            serde_json::json!(normalized),
            fallback_url.as_deref(),
            "User-Agent",
        )
    })
    .await
    .map_err(|error| format!("Subscription User-Agent save task failed: {error}"))?
}

/// Turn the per-subscription "allow local network addresses" switch on or off.
/// When on, this subscription's own host may resolve to a private/LAN address
/// on download and update; every other host (redirect targets included) keeps
/// the full SSRF checks.
#[tauri::command]
pub async fn update_subscription_private_network(
    app: AppHandle,
    name: String,
    allow: bool,
) -> Result<(), String> {
    update_subscription_option(app, name, "allow_private_network", serde_json::json!(allow)).await
}

/// Configure which subscription dialects are fetched on refresh.
#[tauri::command]
pub async fn update_subscription_fetch_as(
    app: AppHandle,
    name: String,
    mode: super::FetchAs,
) -> Result<(), String> {
    update_subscription_option(app, name, "fetch_as", serde_json::json!(mode)).await
}

async fn update_subscription_option(
    app: AppHandle,
    name: String,
    field: &'static str,
    value: serde_json::Value,
) -> Result<(), String> {
    tokio::task::spawn_blocking(move || {
        let paths = ensure_app_storage(&app)?;
        let safe_name = sanitize_config_file_name(name).map_err(|error| error.to_string())?;
        let _transform = crate::lock_profile_transform();
        let _guard = lock_metadata();
        if safe_name == "run_config.yaml" {
            return Err("Cannot modify the active temp config".to_owned());
        }
        if !paths.profiles_dir.join(&safe_name).is_file() {
            return Err(format!("Config not found: {safe_name}"));
        }
        let fallback_url = config_url_from_paths(&paths, &safe_name).ok();
        save_subscription_metadata_field_raw(
            &paths,
            &safe_name,
            field,
            value,
            fallback_url.as_deref(),
            "Subscription option",
        )
    })
    .await
    .map_err(|error| format!("Subscription option save task failed: {error}"))?
}

/// Strip `.yaml`/`.yml` 扩展名（大小写不敏感），返回剩余部分；无扩展名则原样返回。
/// 用于配置名比较时忽略扩展名差异（如 "foo.yaml" vs "foo.yml" / "foo.YAML" / "foo.Yaml"）。
/// 在 Windows/macOS 等大小写不敏感文件系统上，扩展名可能是任意大小写组合。
/// 使用 `str::get` 安全切片，避免多字节 UTF-8 字符（如中文）导致字节索引落在字符中间而 panic。
fn strip_yaml_ext(name: &str) -> &str {
    if name.len() >= 5 {
        if let Some(suffix) = name.get(name.len() - 5..) {
            if suffix.eq_ignore_ascii_case(".yaml") {
                // 此时后 5 字节是 ".yaml"，前缀必然是合法 UTF-8 边界
                return &name[..name.len() - 5];
            }
        }
    }
    if name.len() >= 4 {
        if let Some(suffix) = name.get(name.len() - 4..) {
            if suffix.eq_ignore_ascii_case(".yml") {
                return &name[..name.len() - 4];
            }
        }
    }
    name
}

/// Build the `.yml` fallback name for a missing `.yaml` profile: only the
/// trailing extension is swapped, so `team.yaml.backup` never falls back
/// to the unrelated `team.yml.backup.yml`. The match is case-insensitive
/// so an uppercase `.YAML` name still finds its `.yml` file, while the
/// stem keeps its original spelling. Uses `str::get` like
/// [`strip_yaml_ext`]: a multibyte character straddling the suffix
/// boundary (e.g. a missing `é.yml` / `中.yml`) is a non-match, not a
/// panic — the raw slice would panic before the comparison ever ran.
/// Spellings to try, in order, when the primary delete target is
/// missing: the other extension in lowercase, then in uppercase, then
/// the requested extension in the other casing. The listing matches
/// `.yaml`/`.yml` case-insensitively, so a profile stored as `Foo.YML`
/// (or `Foo.YAML`) is listed but a single lowercase fallback never
/// finds it on a case-sensitive volume. The trailing suffix is ASCII,
/// so cutting it off a Unicode stem cannot land inside a character.
fn delete_fallback_names(clean_name: &str) -> Vec<String> {
    let lower_name = clean_name.to_lowercase();
    let (stem, is_yaml) = if lower_name.ends_with(".yaml") {
        (&clean_name[..clean_name.len() - 5], true)
    } else if lower_name.ends_with(".yml") {
        (&clean_name[..clean_name.len() - 4], false)
    } else {
        return Vec::new();
    };
    // Both extensions in both casings, minus the requested name itself:
    // an already-uppercase ".YAML" request must try the lowercase
    // spelling too, not list itself as its own fallback.
    let (other, same) = if is_yaml {
        ("yml", "yaml")
    } else {
        ("yaml", "yml")
    };
    vec![
        format!("{stem}.{other}"),
        format!("{stem}.{}", other.to_uppercase()),
        format!("{stem}.{same}"),
        format!("{stem}.{}", same.to_uppercase()),
    ]
    .into_iter()
    .filter(|candidate| candidate != clean_name)
    .collect()
}

/// Whether a stored profile spelling is the reserved runtime config.
/// The comparison is exact: a case variant such as `RUN_CONFIG.yaml`
/// is an ordinary listed profile when that is how it is stored
/// (creation and listing both treat only the exact `run_config.yaml`
/// as reserved), while the runtime config's own spelling stays
/// protected.
pub(super) fn is_reserved_config_name(stored_name: &str) -> bool {
    stored_name == "run_config.yaml"
}

/// The name as stored on disk. On a case-insensitive filesystem the
/// request may differ in case from the entry (`FOO.YAML` deletes
/// `foo.yaml`); metadata keys and `last_config` use the stored spelling,
/// so removing them under the request's spelling would leave stale
/// references behind. An exact-case match always wins: on a
/// case-sensitive filesystem `foo.yaml` and `Foo.yaml` can coexist, and
/// taking the first case-insensitive match in `read_dir` order could
/// clear the metadata of the file that was *not* deleted. The
/// case-insensitive fallback compares Unicode lowercases, not ASCII
/// only: on a case-insensitive volume `É.YAML` and `é.YAML` are the
/// same file. It only counts when the requested path resolves to that
/// entry (canonicalize): on a case-sensitive volume the request may
/// name a deleted file while a differently-cased sibling survives, and
/// taking the sibling would mark the wrong profile current. Falls back
/// to the request when the entry is gone.
pub(crate) fn actual_entry_name(dir: &std::path::Path, name: &str) -> String {
    if let Ok(entries) = std::fs::read_dir(dir) {
        // Prefer an exact-case match; remember the first
        // case-insensitive match as a fallback.
        let mut case_insensitive_match: Option<String> = None;
        // And the first normalization-insensitive match: on a
        // normalization-insensitive volume (macOS) a request may use
        // a different Unicode normalization form than the stored
        // spelling, which lowercase comparison cannot see.
        let mut normalization_match: Option<String> = None;
        for entry in entries.flatten() {
            let file_name = entry.file_name().to_string_lossy().into_owned();
            if file_name == name {
                return file_name;
            }
            if normalization_match.is_none()
                && normalized_lower(&file_name) == normalized_lower(name)
            {
                normalization_match = Some(file_name.clone());
            }
            if case_insensitive_match.is_none() && file_name.to_lowercase() == name.to_lowercase() {
                case_insensitive_match = Some(file_name);
            }
        }
        // Only take the case-insensitive match when the requested path
        // actually resolves to that entry: on a case-sensitive volume
        // the request may name a deleted file while a differently-cased
        // sibling survives, and taking the sibling would mark the wrong
        // profile current (or delete the wrong file). On a
        // case-insensitive volume the request resolves to the same
        // entry, so the canonical paths agree.
        if let Some(matched) = case_insensitive_match {
            let same_entry = dir
                .join(name)
                .canonicalize()
                .ok()
                .zip(dir.join(&matched).canonicalize().ok())
                .is_some_and(|(requested, stored)| requested == stored);
            // A dangling symlink's canonicalize always fails — its
            // target does not exist — so the check above never accepts
            // it, and two case variants of one dangling link would be
            // treated as two different files downstream (the scheduler
            // would download it twice). The request path itself
            // resolving is the same proof: `symlink_metadata` does not
            // follow the link, so it succeeds for a dangling link; and
            // on a case-sensitive volume it can only succeed when the
            // request names an entry of its own (an exact match would
            // already have returned), so accepting it cannot claim a
            // sibling.
            let resolves = same_entry || dir.join(name).symlink_metadata().is_ok();
            if resolves {
                return matched;
            }
        }
        // A normalization-insensitive match, same proof as above:
        // canonicalize below cannot serve a symlink (it would give
        // the target's name instead of the link's own), so the
        // stored spelling is found by scanning. On a
        // normalization-sensitive volume the request only resolves
        // when an entry of that exact spelling exists, which the
        // exact match above would already have returned — so
        // accepting it cannot claim a sibling either.
        if let Some(matched) = normalization_match {
            if dir.join(name).symlink_metadata().is_ok() {
                return matched;
            }
        }
    }
    // Normalization-insensitive volumes (macOS): the request may use a
    // different Unicode normalization form than the stored spelling
    // (composed `é` vs decomposed `e` + accent), which lowercase
    // comparison cannot see. The filesystem itself resolves it:
    // canonicalize returns the stored spelling. Only when the resolved
    // file is a direct child of this directory, and only for a
    // non-symlink: canonicalize would give a symlink's target name
    // instead of the link's own name, which is what metadata keys use.
    let entry_path = dir.join(name);
    let is_symlink = entry_path
        .symlink_metadata()
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false);
    if !is_symlink {
        if let Ok(canonical) = entry_path.canonicalize() {
            if let (Some(file_name), Ok(canonical_dir)) =
                (canonical.file_name(), dir.canonicalize())
            {
                if canonical.parent() == Some(canonical_dir.as_path()) {
                    return file_name.to_string_lossy().into_owned();
                }
            }
        }
    }
    name.to_owned()
}

/// Move every settings key that names the old file (any spelling) to
/// the new name, and report whether the map changed. Exact spellings
/// always move; a case variant moves only when no file by that name
/// survives (on a case-sensitive volume it is a different profile).
/// The first exact spelling wins when several keys name the same file;
/// the rest are stale aliases and are dropped. The moved value wins
/// over one already stored under the new name: the rename refuses
/// when a file by the new name exists, so anything under it can only
/// be a leftover from a deleted profile, while the moved value is the
/// live selection of the file being renamed.
fn migrate_settings_keys_for_rename(
    map: &mut std::collections::HashMap<String, String>,
    profiles_dir: &std::path::Path,
    old_names: &[String],
    new_name: &str,
) -> bool {
    let mut moved: Option<String> = None;
    let mut changed = false;
    for old in old_names {
        if let Some(value) = map.remove(old) {
            changed = true;
            if moved.is_none() {
                moved = Some(value);
            }
        }
    }
    // A third spelling (e.g. a key written as `WORK.yaml` while the
    // file is `Work.yaml`): same rule as the metadata alias scan —
    // only a key with no surviving file by that name counts.
    // Compared after NFC normalization, not just lowercasing: an NFD
    // key for an NFC file would otherwise be missed and stay
    // attached to the vanished filename.
    let old_lowers: Vec<String> = old_names
        .iter()
        .map(|name| normalized_lower(name))
        .collect();
    let alias_keys: Vec<String> = map
        .keys()
        .filter(|key| {
            old_lowers
                .iter()
                .any(|lower| normalized_lower(key) == *lower)
                && path_is_absent(&profiles_dir.join(key))
        })
        .cloned()
        .collect();
    for key in alias_keys {
        if let Some(value) = map.remove(&key) {
            changed = true;
            if moved.is_none() {
                moved = Some(value);
            }
        }
    }
    if let Some(value) = moved {
        map.insert(new_name.to_owned(), value);
    }
    changed
}

/// Whether a `last_config` value names the deleted profile.
///
/// The value is normalized (an extensionless `foo` means `foo.yaml`)
/// and compared by stem. A match only counts when no file by that
/// name is left on disk: the same stem can name a surviving sibling
/// with a different extension (`foo.yaml` outlives the deletion of
/// `foo.yml`), and the file may have been recreated by a concurrent
/// save. The selection cleanup now runs inside the deletion
/// transaction, under the transform lock, so a save cannot recreate
/// the file between the check and the reset; the two-phase cleanup
/// re-checks under the settings lock as a second line of defense.
/// The stem checks use the normalized name, not the raw value: for an
/// extensionless value the raw name has no extension and would stat a
/// nonexistent path, resetting a reference to a surviving profile.
fn is_same_config_name(profiles_dir: &std::path::Path, lc: &str, deleted_name: &str) -> bool {
    if lc == deleted_name {
        // The file was just deleted; only reset when it is really
        // gone (see the doc comment). Only a confirmed absence
        // counts: `exists()` returns false for any error, so a
        // transient loss of access to the directory would reset the
        // selection for a profile that is still on disk.
        return path_is_absent(&profiles_dir.join(lc));
    }
    let norm_lc = sanitize_config_file_name(lc.to_owned())
        .or_else(|_| sanitize_config_file_name(format!("{lc}.yaml")))
        .unwrap_or_default();
    let norm_del = sanitize_config_file_name(deleted_name.to_owned()).unwrap_or_default();
    if norm_lc.is_empty() {
        return false;
    }
    // The selected name may differ from the stored spelling in case
    // or Unicode normalization (`FOO.yaml` selected, `foo.yaml` on
    // disk; an NFD value against an NFC file). Compare NFC-normalized
    // lowercases: lowercase alone cannot see that two normalization
    // forms are the same file. A match only counts when nothing by
    // that name is left on disk: the same stem can name a surviving
    // sibling with a different extension (`foo.yaml` outlives the
    // deletion of `foo.yml`), and on a case-sensitive filesystem a
    // differently-cased key can be a distinct surviving file.
    normalized_lower(strip_yaml_ext(&norm_lc)) == normalized_lower(strip_yaml_ext(&norm_del))
        && path_is_absent(&profiles_dir.join(&norm_lc))
}

/// 删除配置后检查 `last_config` 是否悬空（指向已删除的文件）。
/// 如果是，重置为第一个可用配置；如果没有任何配置，置为 `None`。
fn cleanup_dangling_last_config(app: &AppHandle, paths: &super::AppPaths, deleted_name: &str) {
    let state = app.state::<SettingsState>();
    // 判断 last_config 是否指向已删除的配置（规范化 + strip 扩展名后比较）
    // 提取为闭包便于两段锁内复用，避免 TOCTOU 竞态时第二段锁无条件覆盖并发更新
    let is_same_config =
        |lc: &str| -> bool { is_same_config_name(&paths.profiles_dir, lc, deleted_name) };

    // 第一段持锁：只判断是否需要清理，避免在锁内做阻塞 I/O 导致锁竞争
    let needs_cleanup = {
        let settings_guard = state
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        settings_guard
            .last_config
            .as_deref()
            .is_some_and(is_same_config)
    };

    if !needs_cleanup {
        return;
    }

    // 锁外执行阻塞文件系统 I/O：找到第一个可用的配置文件作为替代
    let new_config = super::core_process::first_available_profile(paths).and_then(|p| {
        p.file_name()
            .and_then(|name| name.to_str())
            .map(std::borrow::ToOwned::to_owned)
    });

    // 第二段持锁：再次确认 last_config 仍指向已删除的配置才覆盖，避免并发修改被丢弃
    // 写盘也在锁内完成：锁外写入的旧快照可能晚于更新的快照落盘，把它覆盖回去
    let settings_clone = {
        let mut settings_guard = state
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !settings_guard
            .last_config
            .as_deref()
            .is_some_and(is_same_config)
        {
            return;
        }
        let mut next = settings_guard.clone();
        next.last_config = new_config;
        if let Err(e) = persist_settings(app, &next) {
            // Persist-then-publish: memory keeps matching settings.json.
            drop(settings_guard);
            crate::emit_warn!(
                Config,
                CONFIG_PERSIST_FAILED,
                "Failed to persist settings after last_config cleanup: {e}"
            );
            return;
        }
        *settings_guard = next.clone();
        drop(settings_guard);
        next
    };
    if let Some(name) = &settings_clone.last_config {
        crate::emit_info!(
            Config,
            CONFIG_DANGLING_REF_CLEANED,
            "last_config was dangling (pointed to deleted '{deleted_name}'), reset to '{name}'"
        );
    } else {
        crate::emit_info!(
            Config,
            CONFIG_DANGLING_REF_CLEANED,
            "last_config was dangling (pointed to deleted '{deleted_name}'), reset to None (no profiles left)"
        );
    }
}

/// The actual removal, without taking the profile-transform lock: the
/// caller must hold it (see [`delete_profile_file_transaction`]). The
/// guard keeps the encryption batch from reading the file before the
/// removal and writing it back afterwards.
fn remove_profile_file_inner(path: &std::path::Path) -> Result<(), String> {
    fs::remove_file(path).map_err(|e| format!("Failed to delete file: {e}"))
}

/// Delete a profile file and verify it is actually gone, without taking
/// the profile-transform lock: the caller must hold it (see
/// [`delete_profile_file_transaction`]).
/// On Windows a remove can report success while the file remains
/// (locked), so one attempt is not proof; retries once after a short
/// wait. A retry that finds the file already gone is success: the
/// pending deletion completed during the wait.
fn remove_profile_file_verified_inner(path: &std::path::Path) -> Result<(), String> {
    remove_profile_file_inner(path)?;
    // Verify deletion (Windows may report success but file remains if locked).
    // Only a confirmed absence skips the verification: `Path::exists`
    // returns false for any inspection error, so it would mistake a
    // locked or inaccessible file for a completed deletion.
    if !path_is_absent(path) {
        std::thread::sleep(std::time::Duration::from_millis(100));
        if let Err(err) = remove_profile_file_inner(path) {
            // The pending deletion may have completed during the
            // wait: a missing file is the success we were waiting for.
            // Only a confirmed absence counts: `Path::exists` returns
            // false for any inspection error, so it would mistake a
            // locked or inaccessible file for a completed deletion.
            if path_is_absent(path) {
                return Ok(());
            }
            return Err(err);
        }
        if !path_is_absent(path) {
            return Err("File could not be deleted (locked by another process?)".to_owned());
        }
    }
    Ok(())
}

/// Whether a path is confirmed absent: only a `NotFound` inspection
/// counts. `Path::exists` returns false for *any* error, so it would
/// mistake an inspection failure (a locked or inaccessible file) for
/// a completed deletion and report success while the file remains.
/// The link itself is inspected, not its target: a dangling symlink
/// is a present entry, and removing it is what the delete verified.
fn path_is_absent(path: &std::path::Path) -> bool {
    matches!(
        path.symlink_metadata(),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound
    )
}

/// Lowercase after NFC normalization: on macOS a name may be stored in
/// either Unicode normalization form, and lowercase alone cannot see
/// that two spellings are the same file — an NFD key would miss the
/// filter below and be orphaned in the metadata.
fn normalized_lower(name: &str) -> String {
    use unicode_normalization::UnicodeNormalization as _;
    name.nfc().collect::<String>().to_lowercase()
}

/// Read the compatible raw document without changing stored fields or secrets.
/// Callers hold the metadata lock; deletion also preflights this before unlinking.
fn read_deletion_metadata(
    paths: &super::AppPaths,
) -> Result<Option<(serde_json::Value, bool)>, String> {
    super::crypto::read_metadata_raw(paths)
}

/// Remove every metadata entry that names a deleted profile file.
///
/// Keys may be stored under any case spelling of the name, so an
/// exact-spelling removal leaves aliases behind on case-insensitive
/// volumes. A differently-cased key is removed only when no file by
/// that exact spelling remains: on a case-sensitive filesystem a
/// differently-cased key belongs to a distinct surviving file.
/// `names` lists the spellings known to name the file (stored and
/// request); a key matching any of them case-insensitively is the
/// deleted file's when its own file is gone.
#[cfg(test)]
fn remove_deleted_metadata(paths: &super::AppPaths, names: &[String]) -> Result<(), String> {
    let _guard = lock_metadata();
    remove_deleted_metadata_locked(paths, names)
}

fn remove_deleted_metadata_locked(paths: &super::AppPaths, names: &[String]) -> Result<(), String> {
    let Some((mut metadata, _recovered_backup)) = read_deletion_metadata(paths)? else {
        return Ok(());
    };
    let configs = metadata
        .get_mut("configs")
        .and_then(serde_json::Value::as_object_mut)
        .ok_or("Metadata configs must be an object")?;
    let before = configs.len();
    let lowers: Vec<String> = names.iter().map(|n| normalized_lower(n)).collect();
    let dir = &paths.profiles_dir;
    configs.retain(|key, _| {
        if !lowers.iter().any(|lower| normalized_lower(key) == *lower) {
            return true;
        }
        // An exact spelling always goes; a differently-cased key goes
        // only when its file is gone (see the doc comment). A dangling
        // link still counts as a config (its target may come back), and
        // a file that is temporarily unreadable must keep its metadata
        // too: `exists()` follows the link and returns false for any
        // error, so only a confirmed absence counts.
        if names.iter().any(|n| n == key) {
            return false;
        }
        !path_is_absent(&dir.join(key))
    });
    if configs.len() == before {
        return Ok(());
    }
    let serialized = serde_json::to_string_pretty(&metadata)
        .map_err(|error| format!("Failed to serialize metadata: {error}"))?;
    let metadata_path = paths.profiles_dir.join("metadata.json");
    super::secure_io::write_file_secure_atomic(&metadata_path, &serialized)?;
    {
        let backup_path = paths.profiles_dir.join("metadata.json.bak");
        if let Err(error) = fs::remove_file(&backup_path) {
            if error.kind() != std::io::ErrorKind::NotFound {
                emit_warn!(
                    Config,
                    CONFIG_PERSIST_FAILED,
                    "Deletion committed, but its stale recovery backup could not be removed: {error}"
                );
            }
        }
    }
    Ok(())
}

fn rename_metadata_raw(
    paths: &super::AppPaths,
    stored_old: &str,
    clean_old: &str,
    requested_old: &str,
    clean_new: &str,
) -> Result<(), String> {
    let Some((mut document, _recovered_backup)) = read_deletion_metadata(paths)? else {
        return Ok(());
    };
    let configs = document
        .get_mut("configs")
        .and_then(serde_json::Value::as_object_mut)
        .ok_or("Metadata configs must be an object")?;
    let mut migrated = configs
        .remove(stored_old)
        .or_else(|| configs.remove(clean_old))
        .or_else(|| configs.remove(requested_old));
    let stored_lower = normalized_lower(stored_old);
    let aliases: Vec<String> = configs
        .keys()
        .filter(|key| {
            normalized_lower(key) == stored_lower && path_is_absent(&paths.profiles_dir.join(key))
        })
        .cloned()
        .collect();
    for key in aliases {
        if let Some(value) = configs.remove(&key) {
            if migrated.is_none() {
                migrated = Some(value);
            }
        }
    }
    let Some(value) = migrated else {
        // A local-only rename must not rewrite another profile's secrets.
        return Ok(());
    };
    configs.insert(clean_new.to_owned(), value);
    let serialized = serde_json::to_string_pretty(&document)
        .map_err(|error| format!("Failed to serialize metadata: {error}"))?;
    super::secure_io::write_file_secure_atomic(
        &paths.profiles_dir.join("metadata.json"),
        &serialized,
    )?;
    if let Err(error) = fs::remove_file(paths.profiles_dir.join("metadata.json.bak")) {
        if error.kind() != std::io::ErrorKind::NotFound {
            emit_warn!(
                Config,
                CONFIG_PERSIST_FAILED,
                "Renamed metadata was saved, but its stale recovery backup could not be removed: {error}"
            );
        }
    }
    Ok(())
}

/// Drop the node choice and primary group kept for a deleted profile: a
/// profile created later under the same name is a different file, and
/// must not start on the deleted one's node. Best effort, like the record
/// above: the file is already gone. As for the metadata, a differently
/// spelled key (case, Unicode form) goes too when its own file is absent.
/// A selection saved after this finds the file absent and is not kept
/// (see [`profile_file_is_absent`]).
fn forget_deleted_profile_choices(app: &AppHandle, paths: &super::AppPaths, names: &[String]) {
    let lowers: Vec<String> = names.iter().map(|n| normalized_lower(n)).collect();
    let dir = paths.profiles_dir.clone();
    let gone = |key: &str| {
        lowers.iter().any(|lower| normalized_lower(key) == *lower)
            && (names.iter().any(|n| n == key) || path_is_absent(&dir.join(key)))
    };
    let kept = {
        let state = app.state::<SettingsState>();
        let guard = state
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.last_proxy_selection.keys().any(|k| gone(k))
            || guard.primary_group_preference.keys().any(|k| gone(k))
    };
    if !kept {
        return;
    }
    if let Err(e) = crate::commit_settings(app, |s| {
        s.last_proxy_selection.retain(|k, _| !gone(k));
        s.primary_group_preference.retain(|k, _| !gone(k));
    }) {
        crate::emit_warn!(
            Config,
            CONFIG_PERSIST_FAILED,
            "Failed to drop the node choice of a deleted profile: {e}"
        );
    }
}

/// Whether the profile `name` is confirmed absent from the profiles
/// directory: a node choice or primary group is not saved for it then, so
/// a save that lands after the profile was deleted does not bring its
/// choice back for a later profile of the same name.
#[must_use]
pub fn profile_file_is_absent(paths: &super::AppPaths, name: &str) -> bool {
    path_is_absent(&paths.profiles_dir.join(name))
}

/// Delete one profile file and its metadata entries as a single
/// transform-guarded transaction on the blocking pool.
///
/// Holding the transform guard across the file removal, the
/// verification retry, the metadata cleanup, and the selection
/// cleanup keeps a concurrent save (subscription or user) from
/// recreating the profile in between and having its fresh metadata
/// removed, or its selection reset, while the recreated file
/// survives — the same serialization the subscription save already
/// keeps for its own file swap plus metadata write. The lock is a
/// std mutex a save can hold for a while, so waiting for it must
/// not stall a Tokio worker (same rule as `update_config`).
/// The selection cleanup runs even on partial failure (file gone,
/// metadata not saved): the command still reports the deletion
/// error, but a dangling `last_config` must not be left behind for
/// a retry to trip over.
async fn delete_profile_file_transaction(
    app: AppHandle,
    paths: super::AppPaths,
    target_path: std::path::PathBuf,
    metadata_names: Vec<String>,
    deleted_name: String,
) -> Result<(), String> {
    tokio::task::spawn_blocking(move || {
        // Serialize with legacy migration (see LEGACY_MIGRATION_LOCK):
        // taken before the transform lock, and held across the whole
        // transaction, so a migration cannot load the record, see the
        // file still there, and copy it back after this deletion
        // removes it. The record update below lands inside the same
        // hold, so it cannot be overwritten by a stale record save.
        let _migration_guard = super::core_process::LEGACY_MIGRATION_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _transform_guard = crate::lock_profile_transform();
        let metadata_guard = lock_metadata();
        // Keep preflight, unlink and raw cleanup indivisible to cache cleanup.
        // Unreadable metadata refuses the deletion: unlinking first would
        // leave entries for a file that no longer exists.
        read_deletion_metadata(&paths).map_err(|error| {
            format!("Profile was not deleted because its metadata could not be read: {error}")
        })?;
        let remove_result = remove_profile_file_verified_inner(&target_path);
        let metadata_result = match &remove_result {
            Ok(()) => remove_deleted_metadata_locked(&paths, &metadata_names).map_err(|error| {
                format!("Profile file was deleted, but its metadata cleanup failed: {error}")
            }),
            // If the file could not be removed, metadata stays intact.
            Err(_) => Ok(()),
        };
        drop(metadata_guard);
        if remove_result.is_ok() {
            // Record the deletion, so a later migration does not copy
            // the profile back from its intact legacy source. Best
            // effort: the file is already gone, and a failed write
            // only means the next migration may copy it back once.
            // The failure is still reported: without it, a lost record
            // is silent and the profile's one-time return looks like a
            // bug. The deletion itself still reports success — the file
            // is gone, and failing the delete would not fix the record.
            if !super::core_process::record_legacy_migrated_deletion(
                &paths.app_data_dir,
                &deleted_name,
            ) {
                crate::emit_warn!(
                    Config,
                    CONFIG_PERSIST_FAILED,
                    "Failed to record deleted profile {deleted_name} as migrated: the next migration may copy it back once"
                );
            }
        }
        if remove_result.is_ok() {
            forget_deleted_profile_choices(&app, &paths, &metadata_names);
        }
        cleanup_dangling_last_config(&app, &paths, &deleted_name);
        remove_result.and(metadata_result)
    })
    .await
    .map_err(|e| format!("Profile delete task failed: {e}"))?
}

#[tauri::command]
pub async fn delete_config(app: AppHandle, name: String) -> Result<String, String> {
    let paths = ensure_app_storage(&app)?;

    // Ensure the name has a .yaml/.yml extension. The check is
    // case-insensitive: `Foo.YAML` is already a YAML file, and appending
    // `.yaml` to it would make the file undeletable (neither the primary
    // `Foo.YAML.yaml` nor any fallback would ever match it).
    let lower_name = name.to_lowercase();
    let mut clean_name = if lower_name.ends_with(".yaml") || lower_name.ends_with(".yml") {
        name.clone()
    } else {
        format!("{name}.yaml")
    };

    clean_name = sanitize_config_file_name(clean_name).map_err(|e| e.to_string())?;

    let target_path = paths.profiles_dir.join(&clean_name);
    validate_path_within_dir(&target_path, &paths.profiles_dir).map_err(|e| e.to_string())?;

    // The link itself counts, not just its target: a dangling link is
    // still a config (its target may come back), and `exists()` follows
    // the link, so it would report a dangling profile as missing and
    // leave the link and its metadata behind.
    let file_exists = target_path.symlink_metadata().is_ok();

    if !file_exists {
        // Try the other extension — and the other casings of both
        // extensions — as well. Build each fallback from the sanitized
        // name, not the raw input, and validate it like the primary
        // path: the raw name can carry a drive-relative or otherwise
        // escaping path that `join` would keep.
        for fallback_name in delete_fallback_names(&clean_name) {
            let fallback_path = paths.profiles_dir.join(&fallback_name);
            validate_path_within_dir(&fallback_path, &paths.profiles_dir)
                .map_err(|e| e.to_string())?;

            if fallback_path.symlink_metadata().is_ok() {
                // Use the on-disk spelling for metadata and last_config:
                // on a case-insensitive filesystem the request may differ
                // in case from the entry.
                let stored_fallback = actual_entry_name(&paths.profiles_dir, &fallback_name);
                // Same guard as the primary path: a request for
                // `run_config.yml` would otherwise fall back to the
                // reserved `run_config.yaml` and delete the runtime
                // config. Check the stored spelling, not the request:
                // on a case-insensitive filesystem the request may
                // differ in case from the entry.
                if is_reserved_config_name(&stored_fallback) {
                    return Err("Cannot delete the active temp config".to_owned());
                }
                // File removal, metadata cleanup, and selection cleanup in
                // one transform-guarded transaction (see
                // `delete_profile_file_transaction`).
                delete_profile_file_transaction(
                    app.clone(),
                    paths.clone(),
                    fallback_path,
                    vec![stored_fallback.clone(), fallback_name.clone()],
                    stored_fallback,
                )
                .await?;
                return Ok(format!("Config {fallback_name} deleted"));
            }
        }
        return Err("File does not exist".to_owned());
    }

    // The on-disk spelling, for metadata and last_config: on a
    // case-insensitive filesystem the request may differ in case from
    // the entry. Resolve it before deleting, while the entry exists.
    let stored_name = actual_entry_name(&paths.profiles_dir, &clean_name);

    // The reserved name is the stored spelling: a case variant such as
    // `RUN_CONFIG.yaml` is an ordinary listed profile when that is how
    // it is stored (creation and listing both treat only the exact
    // `run_config.yaml` as reserved), while the runtime config's own
    // spelling stays protected.
    if is_reserved_config_name(&stored_name) {
        return Err("Cannot delete the active temp config".to_owned());
    }

    // File removal, metadata cleanup, and selection cleanup in one
    // transform-guarded transaction: if file deletion fails, metadata
    // stays intact. The request spelling is listed too: metadata can
    // be keyed under the spelling it was stored with, which may differ
    // in case from the file on disk, and the original name in case it
    // was stored with a different key.
    delete_profile_file_transaction(
        app,
        paths.clone(),
        target_path,
        vec![stored_name.clone(), clean_name.clone(), name.clone()],
        stored_name,
    )
    .await?;

    Ok(format!("Config {name} deleted"))
}

#[tauri::command]
#[allow(clippy::needless_pass_by_value)]
pub fn read_config_file(app: AppHandle, config_path: String) -> Result<String, String> {
    let paths = ensure_app_storage(&app)?;
    let config_file_name = sanitize_config_file_name(config_path).map_err(|e| e.to_string())?;
    let (resolved_path, base_dir) = if config_file_name == "run_config.yaml" {
        (
            paths.core_dir.join(&config_file_name),
            paths.core_dir.clone(),
        )
    } else {
        (
            paths.profiles_dir.join(&config_file_name),
            paths.profiles_dir.clone(),
        )
    };

    validate_path_within_dir(&resolved_path, &base_dir).map_err(|e| e.to_string())?;

    if !resolved_path.exists() {
        return Err("Config file not found".to_owned());
    }

    // run_config.yaml is always plaintext; profile files may be encrypted
    if config_file_name == "run_config.yaml" {
        let content = fs::read_to_string(&resolved_path)
            .map_err(|error| format!("Failed to read config: {error}"))?;
        let mut visible: serde_json::Value = serde_yaml::from_str(&content)
            .map_err(|error| format!("Failed to parse runtime config for display: {error}"))?;
        crate::speed_test::remove_private_listeners_from_response(&mut visible);
        serde_yaml::to_string(&visible)
            .map_err(|error| format!("Failed to serialize runtime config for display: {error}"))
    } else {
        read_profile_file(&resolved_path)
    }
}

/// Async so Tauri does not run it on the main thread: a profile save waits for
/// the profile-transform guard, which an encryption batch holds while it
/// rewrites every profile. The work runs on the blocking pool.
#[tauri::command]
pub async fn write_config_file(
    app: AppHandle,
    config_path: String,
    content: String,
) -> Result<String, String> {
    tokio::task::spawn_blocking(move || {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            write_config_file_inner(app, config_path, content)
        }))
        .map_err(|payload| {
            let msg = crate::backend_event::panic_to_string(payload);
            crate::emit_error!(
                Config,
                CONFIG_PANIC_GUARD,
                "Panic in write_config_file: {msg}"
            );
            format!("Internal error in write_config_file: {msg}")
        })
        .and_then(std::convert::identity)
    })
    .await
    .map_err(|e| format!("Config save task failed: {e}"))?
}

/// Parse YAML config content and strip dangerous keys before it is written.
/// Returns the original text unchanged when nothing was removed, so
/// comments and formatting survive a clean save. Kept separate from
/// `write_config_file_inner` so the sanitize step itself is testable
/// without a running Tauri app.
fn sanitize_config_content(content: &str) -> Result<String, String> {
    let value: serde_yaml::Value =
        serde_yaml::from_str(content).map_err(|e| format!("Invalid YAML: {e}"))?;
    let mut sanitized = value.clone();
    zephyr_core::config::sanitizer::remove_dangerous_keys_internal_pub(&mut sanitized, false);
    if sanitized == value {
        Ok(content.to_owned())
    } else {
        let serialized = serde_yaml::to_string(&sanitized)
            .map_err(|e| format!("Failed to serialize sanitized YAML: {e}"))?;
        // Re-serialization drops comments, but the `# URL: ` / `# SUB_INFO: `
        // lines are functional subscription metadata for legacy profiles,
        // so carry them over when the file had to be rewritten. Shared
        // with backup import so the two paths cannot drift apart.
        Ok(crate::backup::preserve_subscription_comments(
            content, serialized,
        ))
    }
}

#[allow(clippy::needless_pass_by_value)]
fn write_config_file_inner(
    app: AppHandle,
    config_path: String,
    content: String,
) -> Result<String, String> {
    let paths = ensure_app_storage(&app)?;
    let config_file_name = sanitize_config_file_name(config_path).map_err(|e| e.to_string())?;
    let (resolved_path, base_dir) = if config_file_name == "run_config.yaml" {
        (
            paths.core_dir.join(&config_file_name),
            paths.core_dir.clone(),
        )
    } else {
        (
            paths.profiles_dir.join(&config_file_name),
            paths.profiles_dir.clone(),
        )
    };

    validate_path_within_dir(&resolved_path, &base_dir).map_err(|e| e.to_string())?;

    // Parse and sanitize YAML content before writing to disk
    let final_content = sanitize_config_content(&content)?;

    // Clear combined-rebuild confirmation both before and after writing (even if
    // the write returns an error after partial bytes hit disk) so a concurrent
    // `start_core` cannot snapshot stale confirmation and an in-flight
    // `prism_rebuild` that read pre-save bytes cannot mark confirmed.
    crate::prism::host::clear_combined_rebuild_confirmed();

    // run_config.yaml is always plaintext; profile files may be encrypted
    let write_result = if config_file_name == "run_config.yaml" {
        write_file_secure(&resolved_path, &final_content)
    } else {
        // Reading the flag and writing the file under the same guard is what
        // makes the save safe: `patch_settings`' encryption batch holds this
        // lock while it rewrites every profile, so without it a save could land
        // between the batch's read of this file and its write of it, and the
        // batch would then overwrite the saved content with its stale copy.
        //
        // Taken *before* the settings lock, matching `patch_settings`, which
        // reads the authoritative value under that lock while holding this one.
        // The reverse order would deadlock the two.
        save_profile_file(&app, &resolved_path, &final_content)
    };
    crate::prism::host::clear_combined_rebuild_confirmed();
    write_result?;

    Ok("Config saved".to_owned())
}

#[tauri::command]
#[allow(clippy::needless_pass_by_value)]
pub fn open_config_folder(app: AppHandle) -> Result<String, String> {
    let paths = ensure_app_storage(&app)?;
    let target = paths.profiles_dir;

    tauri_plugin_opener::open_path(&target, None::<&str>)
        .map_err(|e| format!("Failed to open config folder: {e}"))?;

    Ok(target.to_string_lossy().into_owned())
}

/// Async for the same reason as [`write_config_file`]: the rename waits for the
/// profile-transform guard, so it runs on the blocking pool, not the main thread.
#[tauri::command]
pub async fn rename_config(
    app: AppHandle,
    old_name: String,
    new_name: String,
) -> Result<String, String> {
    tokio::task::spawn_blocking(move || rename_config_blocking(app, old_name, new_name))
        .await
        .map_err(|e| format!("Config rename task failed: {e}"))?
}

#[allow(clippy::needless_pass_by_value)]
fn rename_config_blocking(
    app: AppHandle,
    old_name: String,
    new_name: String,
) -> Result<String, String> {
    let paths = ensure_app_storage(&app)?;

    // Sanitize old name
    let lower_old = old_name.to_lowercase();
    let mut clean_old = if lower_old.ends_with(".yaml") || lower_old.ends_with(".yml") {
        old_name.clone()
    } else {
        format!("{old_name}.yaml")
    };
    clean_old = sanitize_config_file_name(clean_old).map_err(|e| e.to_string())?;
    if clean_old == "run_config.yaml" {
        return Err("Cannot rename the active temp config".to_owned());
    }

    // Sanitize new name
    let lower_new = new_name.to_lowercase();
    let mut clean_new = if lower_new.ends_with(".yaml") || lower_new.ends_with(".yml") {
        new_name
    } else {
        format!("{new_name}.yaml")
    };
    clean_new = sanitize_config_file_name(clean_new).map_err(|e| e.to_string())?;
    if clean_new == "run_config.yaml" {
        return Err("Cannot use reserved name 'run_config'".to_owned());
    }

    let old_path = paths.profiles_dir.join(&clean_old);
    let new_path = paths.profiles_dir.join(&clean_new);
    validate_path_within_dir(&old_path, &paths.profiles_dir).map_err(|e| e.to_string())?;
    validate_path_within_dir(&new_path, &paths.profiles_dir).map_err(|e| e.to_string())?;

    // The link itself counts, not just its target: a dangling link is
    // still a config, and `exists()` follows the link, so it would
    // refuse to rename a dangling profile. The destination check below
    // uses `symlink_metadata()` for the same reason: a dangling link
    // at the new name still occupies it (`exists()` would return
    // false for it and let the rename replace the link).
    if old_path.symlink_metadata().is_err() {
        return Err(format!("Config '{clean_old}' does not exist"));
    }
    if clean_old == clean_new {
        return Err("New name is the same as the current name".to_owned());
    }
    if new_path.symlink_metadata().is_ok() {
        return Err(format!("A config named '{clean_new}' already exists"));
    }

    // Update last_config setting if it references the old name
    // Also migrate last_proxy_selection key from old name to new name
    let mut last_config_updated = false;

    // Rename file + update metadata + migrate settings references +
    // sync the runtime path under one transform lock: resolving the
    // publishing the new name outside it would let a concurrent
    // overwrite or delete slip in between (a stale metadata
    // migration, or last_config published for a file that is
    // already gone). Holding the lock also keeps
    // cleanup_metadata_cache from removing the metadata entry while
    // the file is temporarily absent.
    // Declared outside the block so the runtime sync below can compare
    // against it; assigned under the transform lock, where the spelling
    // has to be resolved (before the rename moves the file).
    let stored_old: String;
    {
        // The encryption batch rewrites every profile it read, so a rename that
        // lands between its read and write would leave a stale copy at the old
        // name. Taken before the metadata lock, matching the profile writers.
        let _transform_guard = crate::lock_profile_transform();
        // Resolve the stored spelling under the transform lock, while
        // the old file still exists: on a case-insensitive volume the
        // request may differ in case from the entry, and the metadata
        // and preferences are keyed under the stored spelling.
        // Migrating them by the request spelling would orphan them,
        // and a later listing would delete the orphaned metadata.
        // Resolving it before the lock would let a concurrent
        // overwrite change the disk spelling first, and the rename
        // would then migrate the stale record.
        stored_old = actual_entry_name(&paths.profiles_dir, &clean_old);
        // The reserved name is the stored spelling, not the request
        // one: on a case-insensitive volume `RUN_CONFIG.YAML` resolves
        // to the runtime file, and the exact check on `clean_old`
        // above would let it through. The delete path checks the
        // stored spelling the same way.
        if is_reserved_config_name(&stored_old) {
            return Err("Cannot rename the active temp config".to_owned());
        }
        let _guard = lock_metadata();
        // Re-validate under lock: a concurrent command may have created new_path
        // between the pre-lock check and here. The link itself counts,
        // as above: a dangling link at the new name still occupies it.
        if new_path.symlink_metadata().is_ok() {
            return Err(format!("A config named '{clean_new}' already exists"));
        }
        std::fs::rename(&old_path, &new_path)
            .map_err(|e| format!("Failed to rename config: {e}"))?;
        if let Err(e) = rename_metadata_raw(&paths, &stored_old, &clean_old, &old_name, &clean_new)
        {
            // Rollback: rename file back to old path
            if let Err(rn_err) = std::fs::rename(&new_path, &old_path) {
                emit_warn!(
                    Config,
                    CONFIG_PERSIST_FAILED,
                    "Rollback: failed to rename {clean_new} back to {clean_old}: {rn_err}"
                );
            }
            return Err(format!("Failed to save metadata: {e}"));
        }

        // Update last_config setting if it references the old name,
        // still under the transform lock (see the block comment
        // above): a concurrent delete in between would otherwise
        // leave last_config pointing at a file that is already gone.
        // Also migrate last_proxy_selection key from old name to new name.
        {
            let state = app.state::<crate::SettingsState>();
            let mut guard = state
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut dirty = false;

            // Update last_config if it names the old file, using the
            // same comparison as the deletion cleanup
            // (`is_same_config_name`): an extensionless value (`foo`
            // means `foo.yaml`) and a differently-cased spelling count
            // too, while a surviving sibling with a different extension
            // (`foo.yml` outliving `foo.yaml`) does not. The old file
            // was already renamed away above, so the absence check
            // inside reads the same state as the deletion path.
            if guard
                .last_config
                .as_deref()
                .is_some_and(|lc| is_same_config_name(&paths.profiles_dir, lc, &stored_old))
            {
                guard.last_config = Some(clean_new.clone());
                dirty = true;
                last_config_updated = true;
            }

            // Migrate the proxy selection and primary group preference
            // keys: any key naming the old file (any spelling) moves to
            // the new name, so a selection saved under a case variant
            // does not go stale. The old spellings are the stored one,
            // the sanitized request, and the raw request.
            let old_names = [stored_old.clone(), clean_old, old_name];
            if migrate_settings_keys_for_rename(
                &mut guard.last_proxy_selection,
                &paths.profiles_dir,
                &old_names,
                &clean_new,
            ) {
                dirty = true;
            }
            if migrate_settings_keys_for_rename(
                &mut guard.primary_group_preference,
                &paths.profiles_dir,
                &old_names,
                &clean_new,
            ) {
                dirty = true;
            }

            // Persist under the lock: a snapshot written after releasing it could
            // land after a newer one and revert it on disk. Memory keeps the
            // migrated keys even if the write fails, since the file is renamed.
            if dirty {
                if let Err(e) = crate::persist_settings(&app, &guard) {
                    emit_error!(
                        Config,
                        CONFIG_SAVE_FAILED,
                        "Failed to persist settings: {e}"
                    );
                }
            }
            drop(guard);
        }

        // Sync runtime CoreState.last_config_path under the same
        // transform lock: two overlapping renames must publish in
        // file-move order. Published after the lock, the first one's
        // write could land after the second's and point the runtime
        // at a file that no longer exists. Only when the runtime
        // still points at the old file; the runtime path keeps the
        // spelling the file was selected under, so any of the old
        // spellings counts. Locking CoreState under the transform
        // guard follows the established order (transform first, then
        // the state lock, as the backup commit does); nothing takes
        // the transform lock while holding CoreState.
        if last_config_updated {
            let mihomo = app.state::<CoreState>();
            if let Ok(mut guard) = mihomo.0.lock() {
                // Same comparison as the settings migration above
                // (`is_same_config_name`): the runtime path keeps the
                // spelling the file was selected under, so an exact
                // string match misses a case or normalization variant
                // (`WORK.yaml` selected, `Work.yaml` on disk) and the
                // runtime path would stay stale — the next start then
                // silently falls back to another profile instead of
                // the renamed one.
                if guard
                    .last_config_path()
                    .is_some_and(|path| is_same_config_name(&paths.profiles_dir, path, &stored_old))
                {
                    guard.set_last_config_path(Some(clean_new.clone()));
                }
            };
        }
    }

    // The callers use the result as the new file name (sanitised, with extension).
    Ok(clean_new)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn profile_kernel_removal_rechecks_explicit_overrides_and_never_edits_them() {
        let dir = tempfile::tempdir().unwrap();
        let paths = super::super::AppPaths {
            profiles_dir: dir.path().to_owned(),
            core_dir: dir.path().to_owned(),
            app_data_dir: dir.path().to_owned(),
        };
        let kind = zephyr_kernel::KernelKind::SingBox;
        let path = dir.path().join("metadata.json");
        for name in ["inactive.yaml", "default.yml", "other.yaml"] {
            fs::write(dir.path().join(name), "rules: []").unwrap();
        }
        let metadata = serde_json::json!({"configs": {
            "inactive.yaml": {"kernel":kind}, "other.yaml": {"kernel":"mihomo"},
            "deleted.yaml": {"kernel":kind}
        }})
        .to_string();
        assert_eq!(
            retire_profile_pin(&paths, kind, |_| panic!(), || 1),
            Ok(Some(1))
        );
        fs::write(&path, &metadata).unwrap();
        let default = KernelSelection::MIHOMO.for_profile(Some(kind));
        assert!(list_profiles(&paths, default)
            .iter()
            .take(2)
            .all(|p| p.effective_kernel == Some(default)));
        let confirm = |names: &[String]| {
            assert_eq!(names, ["inactive.yaml"]);
            true
        };
        assert_eq!(
            retire_profile_pin(&paths, kind, |_| false, || panic!()),
            Ok(None)
        );
        assert_eq!(retire_profile_pin(&paths, kind, confirm, || 2), Ok(Some(2)));
        assert_eq!(fs::read_to_string(&path).unwrap(), metadata);
        let changed = |names: &[String]| {
            let _guard = lock_metadata();
            fs::write(dir.path().join("deleted.yaml"), "rules: []").unwrap();
            confirm(names)
        };
        assert_eq!(
            retire_profile_pin(&paths, kind, changed, || panic!()),
            Err("KERNEL_PROFILE_CHANGED")
        );
        fs::write(dir.path().join("metadata.json.bak"), &metadata).unwrap();
        fs::write(&path, "broken").unwrap();
        assert_eq!(
            retire_profile_pin(&paths, kind, |_| panic!(), || panic!()),
            Err("KERNEL_PROFILE_UNAVAILABLE")
        );
    }

    #[test]
    fn profile_kernel_listing_preserves_files_and_isolates_unknown_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let paths = super::super::AppPaths {
            profiles_dir: dir.path().to_owned(),
            core_dir: dir.path().to_owned(),
            app_data_dir: dir.path().to_owned(),
        };
        let names = ["a.yaml", "b.yml", "c.yaml"];
        for name in names {
            fs::write(dir.path().join(name), "# URL: https://example.org/old").unwrap();
        }
        let path = dir.path().join("metadata.json");
        let family = zephyr_kernel::KernelKind::SingBox;
        let mixed = serde_json::json!({"configs": {
            "a.yaml": {"kernel":"unknown"}, "b.yml": {"user_agent":"fixture"},
            "c.yaml": {"kernel":family,"graft":{"variants":1,"added":2,"verifiedVersion":true,"extra":"private"}}
        }})
        .to_string();
        for text in [mixed.as_str(), "broken"] {
            fs::write(&path, text).unwrap();
            let rows = list_profiles(&paths, KernelSelection::MIHOMO);
            assert_eq!(
                rows.iter().map(|row| row.name.as_str()).collect::<Vec<_>>(),
                names
            );
            let [a, b, c] = rows.as_slice() else {
                panic!("missing profile")
            };
            assert!(a.metadata_unavailable && a.url.is_none());
            assert_eq!(a.kernel_source, KernelSource::Unknown);
            assert_eq!(a.effective_kernel, None);
            if text == "broken" {
                assert!(rows
                    .iter()
                    .all(|row| row.metadata_unavailable && row.url.is_none()));
            } else {
                assert!(!b.metadata_unavailable && !c.metadata_unavailable);
                assert_eq!(b.user_agent.as_deref(), Some("fixture"));
                assert_eq!(b.kernel_source, KernelSource::Default);
                assert_eq!(b.effective_kernel, Some(KernelSelection::MIHOMO));
                assert_eq!(c.kernel, Some(family));
                assert_eq!(c.kernel_source, KernelSource::Override);
                assert_eq!(c.effective_kernel.unwrap().kind, family);
                let row = serde_json::to_value(c).unwrap();
                assert_eq!(
                    row["graft"],
                    serde_json::json!({"variants":1,"added":2,"verifiedVersion":true})
                );
            }
            assert!(super::super::crypto::load_metadata_strict(&paths).is_err());
            assert_eq!(fs::read_to_string(&path).unwrap(), text);
        }
    }

    #[test]
    fn profile_kernel_listing_resolves_a_hundred_rows_without_a_runtime() {
        let dir = tempfile::tempdir().unwrap();
        let paths = super::super::AppPaths {
            profiles_dir: dir.path().to_owned(),
            core_dir: dir.path().to_owned(),
            app_data_dir: dir.path().to_owned(),
        };
        for index in 0..100 {
            fs::write(dir.path().join(format!("{index:02}.yaml")), "rules: []").unwrap();
        }
        fs::write(
            dir.path().join("metadata.json"),
            r#"{"configs":{"00.yaml":{"kernel":"mihomo"},"01.yaml":{"kernel":"sing-box"}}}"#,
        )
        .unwrap();
        let default = KernelSelection::MIHOMO.for_profile(Some(zephyr_kernel::KernelKind::SingBox));
        let rows = list_profiles(&paths, default);
        assert_eq!(rows.len(), 100);
        assert!(rows.iter().all(|row| row.kernel_evidence.is_none()));
        assert_eq!(rows[0].effective_kernel, Some(KernelSelection::MIHOMO));
        assert_eq!(rows[0].kernel_source, KernelSource::Override);
        assert_eq!(rows[1].kernel_source, KernelSource::Override);
        assert!(rows[1..]
            .iter()
            .all(|row| row.effective_kernel == Some(default)));
        assert!(rows[2..]
            .iter()
            .all(|row| row.kernel_source == KernelSource::Default));
    }

    // ── mask_url tests ─────────────────────────────────────────────────────

    #[test]
    fn test_mask_long_domain() {
        let result =
            mask_url("https://very-long-domain-name.example.com/path/to/config?token=secret");
        assert!(result.contains("***"));
        assert!(!result.contains("very-long-domain-name"));
        assert!(!result.contains("secret"));
    }

    #[test]
    fn test_mask_short_domain() {
        let result = mask_url("https://ab.cd/path");
        assert!(result.contains("***"));
    }

    #[test]
    fn test_mask_invalid_url() {
        let result = mask_url("not-a-url");
        assert_eq!(result, "***");
    }

    #[test]
    fn test_mask_ip_url() {
        let result = mask_url("http://192.168.1.1:7890/api");
        assert!(result.contains("***"));
    }

    #[test]
    fn test_mask_preserves_scheme() {
        let result = mask_url("https://example.com/path");
        assert!(result.starts_with("https://"));
    }

    #[test]
    fn test_mask_http_scheme() {
        let result = mask_url("http://example.com/path");
        assert!(result.starts_with("http://"));
    }

    #[test]
    fn test_mask_hides_path_and_query() {
        let result = mask_url("https://example.com/secret/path?token=abc123");
        assert!(!result.contains("/secret/path"));
        assert!(!result.contains("token=abc123"));
        assert!(result.ends_with("/***"));
    }

    // ── dangerous_keys tests ───────────────────────────────────────────────

    #[test]
    fn test_top_level_script_removed() {
        let yaml = "script: test.js\nport: 7890";
        let mut value: serde_yaml::Value = serde_yaml::from_str(yaml).unwrap();
        zephyr_core::config::sanitizer::remove_dangerous_keys_internal_pub(&mut value, false);
        assert!(!value
            .as_mapping()
            .unwrap()
            .contains_key(serde_yaml::Value::String("script".to_owned())));
        assert!(value
            .as_mapping()
            .unwrap()
            .contains_key(serde_yaml::Value::String("port".to_owned())));
    }

    #[test]
    fn test_nested_script_in_proxy_group_removed() {
        let yaml = r"
proxy-groups:
  - name: test
    type: select
    script: malicious.js
    proxies:
      - proxy1
";
        let mut value: serde_yaml::Value = serde_yaml::from_str(yaml).unwrap();
        zephyr_core::config::sanitizer::remove_dangerous_keys_internal_pub(&mut value, false);

        let groups = value.get("proxy-groups").unwrap().as_sequence().unwrap();
        let group = groups.first().unwrap().as_mapping().unwrap();
        assert!(!group.contains_key(serde_yaml::Value::String("script".to_owned())));
        assert!(group.contains_key(serde_yaml::Value::String("name".to_owned())));
    }

    #[test]
    fn test_provider_path_removed() {
        let yaml = r"
proxy-providers:
  my-provider:
    type: http
    url: https://example.com/proxies.yaml
    path: /etc/passwd
    interval: 3600
";
        let mut value: serde_yaml::Value = serde_yaml::from_str(yaml).unwrap();
        zephyr_core::config::sanitizer::remove_dangerous_keys_internal_pub(&mut value, false);

        let providers = value.get("proxy-providers").unwrap().as_mapping().unwrap();
        let provider = providers
            .get(serde_yaml::Value::String("my-provider".to_owned()))
            .unwrap()
            .as_mapping()
            .unwrap();
        assert!(!provider.contains_key(serde_yaml::Value::String("path".to_owned())));
        assert!(provider.contains_key(serde_yaml::Value::String("type".to_owned())));
    }

    #[test]
    fn test_non_provider_path_preserved() {
        let yaml = r#"
tun:
  enable: false
  stack: system
  dns-hijack:
    - any:53
    - tcp://any:53
proxies:
  - name: "test"
    type: ss
    server: 127.0.0.1
    port: 8388
"#;
        let mut value: serde_yaml::Value = serde_yaml::from_str(yaml).unwrap();
        zephyr_core::config::sanitizer::remove_dangerous_keys_internal_pub(&mut value, false);

        let proxies = value.get("proxies").unwrap().as_sequence().unwrap();
        let proxy = proxies.first().unwrap().as_mapping().unwrap();
        assert!(proxy.contains_key(serde_yaml::Value::String("port".to_owned())));
    }

    #[test]
    fn test_deeply_nested_script_removed() {
        let yaml = r#"
rules:
  - SCRIPT,test.js,DIRECT
  - MATCH,PROXY
script:
  code: |
    function main() { return "malicious" }
"#;
        let mut value: serde_yaml::Value = serde_yaml::from_str(yaml).unwrap();
        zephyr_core::config::sanitizer::remove_dangerous_keys_internal_pub(&mut value, false);

        assert!(!value
            .as_mapping()
            .unwrap()
            .contains_key(serde_yaml::Value::String("script".to_owned())));
    }

    #[test]
    fn test_script_path_removed() {
        let yaml = r"
script-path: /malicious/script.js
mode: rule
";
        let mut value: serde_yaml::Value = serde_yaml::from_str(yaml).unwrap();
        zephyr_core::config::sanitizer::remove_dangerous_keys_internal_pub(&mut value, false);

        assert!(!value
            .as_mapping()
            .unwrap()
            .contains_key(serde_yaml::Value::String("script-path".to_owned())));
    }

    #[test]
    fn test_provider_without_path_preserved() {
        let yaml = r"
rule-providers:
  my-rules:
    type: http
    url: https://example.com/rules.yaml
    interval: 86400
";
        let mut value: serde_yaml::Value = serde_yaml::from_str(yaml).unwrap();
        zephyr_core::config::sanitizer::remove_dangerous_keys_internal_pub(&mut value, false);

        let providers = value.get("rule-providers").unwrap().as_mapping().unwrap();
        assert!(providers.contains_key(serde_yaml::Value::String("my-rules".to_owned())));
    }

    #[test]
    fn test_write_config_file_sanitizes_yaml_content() {
        let dirty_yaml = r"
script: evil.js
external-controller-unix: /tmp/evil.sock
proxy-providers:
  p:
    type: http
    url: https://example.com/p.yaml
    path: /etc/passwd
port: 7890
";
        let sanitized_str = sanitize_config_content(dirty_yaml).expect("valid YAML");
        assert!(!sanitized_str.contains("evil.js"));
        assert!(!sanitized_str.contains("/tmp/evil.sock"));
        assert!(!sanitized_str.contains("/etc/passwd"));
        assert!(sanitized_str.contains("7890"));
    }

    #[test]
    fn test_write_config_file_rejects_invalid_yaml() {
        let invalid_yaml = "rules: [unclosed sequence";
        assert!(sanitize_config_content(invalid_yaml).is_err());
    }

    #[test]
    fn test_write_config_file_keeps_clean_content_untouched() {
        let clean_yaml = "# subscription: https://example.com/sub.yaml\nport: 7890\n";
        assert_eq!(
            sanitize_config_content(clean_yaml).expect("valid YAML"),
            clean_yaml
        );
    }

    #[test]
    fn test_write_config_file_keeps_subscription_url_when_sanitizing() {
        let dirty_yaml = "# URL: https://example.com/sub.yaml\n# SUB_INFO: upload=0\nscript: evil.js\nport: 7890\n";
        let out = sanitize_config_content(dirty_yaml).expect("valid YAML");
        assert!(!out.contains("evil.js"));
        assert!(out.contains("# URL: https://example.com/sub.yaml"));
        assert!(out.contains("# SUB_INFO: upload=0"));
        assert!(out.contains("7890"));
    }

    // ── delete_fallback_names tests ────────────────────────────────────────

    #[test]
    fn test_delete_fallback_names_covers_case_variants() {
        // The other extension first (lowercase, then uppercase), then
        // the requested extension in the other casing — so a listed
        // `Foo.YML` or `Foo.YAML` is deletable by its bare name on a
        // case-sensitive volume.
        assert_eq!(
            delete_fallback_names("foo.yaml"),
            ["foo.yml", "foo.YML", "foo.YAML"].map(str::to_owned)
        );
        assert_eq!(
            delete_fallback_names("Foo.YAML"),
            ["Foo.yml", "Foo.YML", "Foo.yaml"].map(str::to_owned)
        );
        assert_eq!(
            delete_fallback_names("foo.yml"),
            ["foo.yaml", "foo.YAML", "foo.YML"].map(str::to_owned)
        );
        // Not a trailing .yaml/.yml: no fallback, never a different file.
        assert!(delete_fallback_names("team.yaml.backup").is_empty());
        assert!(delete_fallback_names("foo.txt").is_empty());
    }

    #[test]
    fn test_delete_fallback_names_unicode_names_do_not_panic() {
        // Slicing the ASCII suffix off a multibyte stem cannot land
        // inside a character.
        assert_eq!(
            delete_fallback_names("é.yaml"),
            ["é.yml", "é.YML", "é.YAML"].map(str::to_owned)
        );
        assert_eq!(
            delete_fallback_names("中.yml"),
            ["中.yaml", "中.YAML", "中.YML"].map(str::to_owned)
        );
    }

    // ── actual_entry_name tests ────────────────────────────────────────────

    #[test]
    fn test_actual_entry_name_keeps_stored_spelling() {
        // `TempDir` cleans up on drop, including on a failed assertion:
        // a fixed `temp_dir` name would leave a stale directory behind
        // after a panic.
        let tempdir = tempfile::tempdir().unwrap();
        let dir = tempdir.path();
        std::fs::write(dir.join("foo.yaml"), "port: 7890\n").unwrap();

        // A differently-cased request resolves to the stored spelling
        // on a case-insensitive volume, so metadata removal and
        // last_config cleanup match the entry. On a case-sensitive
        // volume the request names a different (missing) file, so it
        // comes back as requested instead of claiming the surviving
        // sibling as current.
        let case_insensitive = dir.join("FOO.YAML").exists();
        assert_eq!(
            actual_entry_name(dir, "FOO.YAML"),
            if case_insensitive {
                "foo.yaml"
            } else {
                "FOO.YAML"
            }
        );
        assert_eq!(actual_entry_name(dir, "foo.yaml"), "foo.yaml");
        // A missing entry comes back as requested.
        assert_eq!(actual_entry_name(dir, "missing.yaml"), "missing.yaml");

        // Unicode case folding, not ASCII only: on a case-insensitive
        // volume `É.YAML` and `é.YAML` are the same file.
        std::fs::write(dir.join("é.YAML"), "port: 7892\n").unwrap();
        assert_eq!(
            actual_entry_name(dir, "É.YAML"),
            if dir.join("É.YAML").exists() {
                "é.YAML"
            } else {
                "É.YAML"
            }
        );

        // On a case-sensitive filesystem both casings can coexist: the
        // exact match must win, or deleting one would clear the other's
        // metadata. On a case-insensitive filesystem the second write
        // lands on the same file, so only check coexistence when both
        // entries are really there.
        std::fs::write(dir.join("Foo.yaml"), "port: 7891\n").unwrap();
        let entries: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        if entries.iter().any(|n| n == "foo.yaml") && entries.iter().any(|n| n == "Foo.yaml") {
            assert_eq!(actual_entry_name(dir, "Foo.yaml"), "Foo.yaml");
            assert_eq!(actual_entry_name(dir, "foo.yaml"), "foo.yaml");
            // With no exact match (`FOO.YAML`): on a case-sensitive
            // volume the request names a missing file and comes back as
            // requested — taking a sibling would mark the wrong profile
            // current. On a case-insensitive volume either stored
            // spelling is a valid answer; read_dir order decides, so
            // don't pin it.
            if dir.join("FOO.YAML").exists() {
                assert!(matches!(
                    actual_entry_name(dir, "FOO.YAML").as_str(),
                    "foo.yaml" | "Foo.yaml"
                ));
            } else {
                assert_eq!(actual_entry_name(dir, "FOO.YAML"), "FOO.YAML");
            }
        }
    }

    #[test]
    #[cfg(unix)]
    fn test_actual_entry_name_dangling_symlink_case_variant() {
        // A dangling symlink's canonicalize always fails, so the
        // case-insensitive check never accepts it — yet the request
        // path itself resolving is the same proof. Two case variants
        // of one dangling link must come back as one file, or the
        // scheduler groups them separately and downloads the same
        // link twice. On a case-sensitive volume the request names a
        // missing file and comes back as requested.
        let unique = format!("zephyr_test_entry_dangling_{}", std::process::id());
        let dir = std::env::temp_dir().join(&unique);
        std::fs::create_dir_all(&dir).unwrap();
        std::os::unix::fs::symlink(dir.join("missing-target.yaml"), dir.join("Foo.yaml")).unwrap();
        let resolves = dir.join("foo.yaml").symlink_metadata().is_ok();
        assert_eq!(
            actual_entry_name(&dir, "foo.yaml"),
            if resolves { "Foo.yaml" } else { "foo.yaml" }
        );
        assert_eq!(actual_entry_name(&dir, "Foo.yaml"), "Foo.yaml");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_is_reserved_config_name_exact_only() {
        assert!(is_reserved_config_name("run_config.yaml"));
        assert!(!is_reserved_config_name("RUN_CONFIG.yaml"));
        assert!(!is_reserved_config_name("Run_Config.yaml"));
        assert!(!is_reserved_config_name("run_config.yml"));
        assert!(!is_reserved_config_name("my-run_config.yaml"));
        assert!(!is_reserved_config_name(""));
    }

    #[test]
    fn test_is_same_config_name_extensionless_survivor() {
        let unique = format!("zephyr_test_same_config_{}", std::process::id());
        let dir = std::env::temp_dir().join(&unique);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("foo.yaml"), "port: 7890\n").unwrap();
        // An extensionless `foo` selects `foo.yaml`, which survives the
        // deletion of the distinct `FOO.yaml`: the reference is not
        // dangling. The old check stat'ed the raw `foo` (no extension)
        // and would have reset it anyway.
        assert!(!is_same_config_name(&dir, "foo", "FOO.yaml"));
        // Once `foo.yaml` is gone too, the reference is dangling.
        std::fs::remove_file(dir.join("foo.yaml")).unwrap();
        assert!(is_same_config_name(&dir, "foo", "FOO.yaml"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_is_same_config_name_surviving_sibling_and_recreation() {
        let unique = format!("zephyr_test_same_config_sib_{}", std::process::id());
        let dir = std::env::temp_dir().join(&unique);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("foo.yaml"), "port: 7890\n").unwrap();
        std::fs::write(dir.join("foo.yml"), "port: 7891\n").unwrap();
        // Same stem, different extension: deleting `foo.yml` must not
        // reset a selection pointing at the surviving `foo.yaml`.
        assert!(!is_same_config_name(&dir, "foo.yaml", "foo.yml"));
        assert!(!is_same_config_name(&dir, "foo.yml", "foo.yaml"));
        // Once the sibling is gone too, the reference is dangling.
        std::fs::remove_file(dir.join("foo.yaml")).unwrap();
        assert!(is_same_config_name(&dir, "foo.yaml", "foo.yml"));
        // An exact match counts only while the file is really gone: a
        // concurrent save may have recreated it after the deletion.
        std::fs::write(dir.join("foo.yml"), "port: 7891\n").unwrap();
        assert!(!is_same_config_name(&dir, "foo.yml", "foo.yml"));
        std::fs::remove_file(dir.join("foo.yml")).unwrap();
        assert!(is_same_config_name(&dir, "foo.yml", "foo.yml"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn interval_edit_accepts_positional_metadata_without_decoding_secrets() {
        let dir = tempfile::tempdir().unwrap();
        let paths = crate::core_manager::AppPaths {
            app_data_dir: dir.path().to_path_buf(),
            core_dir: dir.path().to_path_buf(),
            profiles_dir: dir.path().to_path_buf(),
        };
        let primary = dir.path().join("metadata.json");
        let original = serde_json::json!([{
            "sub.yaml": ["opaque-url", "opaque-info", 7, 60, "custom-agent"],
            "other.yaml": {"url": "other-opaque", "future": [1, 2]}
        }]);
        std::fs::write(&primary, original.to_string()).unwrap();
        let _guard = lock_metadata();
        save_subscription_interval_raw(&paths, "sub.yaml", 120, None).unwrap();
        let saved: serde_json::Value =
            serde_json::from_slice(&std::fs::read(primary).unwrap()).unwrap();
        assert_eq!(saved["configs"]["sub.yaml"]["auto_update_interval"], 120);
        assert_eq!(saved["configs"]["sub.yaml"]["url"], "opaque-url");
        assert_eq!(saved["configs"]["sub.yaml"]["sub_info"], "opaque-info");
        assert_eq!(saved["configs"]["sub.yaml"]["last_updated"], 7);
        assert_eq!(saved["configs"]["sub.yaml"]["user_agent"], "custom-agent");
        assert_eq!(saved["configs"]["other.yaml"], original[0]["other.yaml"]);
    }

    #[test]
    fn interval_edit_preserves_unreadable_ciphertext_and_unknown_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let paths = crate::core_manager::AppPaths {
            app_data_dir: dir.path().to_path_buf(),
            core_dir: dir.path().to_path_buf(),
            profiles_dir: dir.path().to_path_buf(),
        };
        let path = dir.path().join("metadata.json");
        let original = serde_json::json!({"future": 7, "configs": {
            "sub.yaml": {"url": "unreadable-ciphertext", "sub_info": "unreadable-info", "future": [1, 2]},
            "local.yaml": {"url": null, "sub_info": null}
        }});
        std::fs::write(&path, original.to_string()).unwrap();
        let _guard = lock_metadata();
        save_subscription_interval_raw(&paths, "sub.yaml", 60, None).unwrap();
        save_subscription_interval_raw(&paths, "local.yaml", 0, None).unwrap();
        let mut expected = original;
        expected["configs"]["sub.yaml"]["auto_update_interval"] = serde_json::json!(60);
        expected["configs"]["local.yaml"]["auto_update_interval"] = serde_json::Value::Null;
        let saved: serde_json::Value =
            serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        assert_eq!(saved, expected);
        let metadata_path = dir.path().join("metadata.json");
        let backup_path = dir.path().join("metadata.json.bak");
        std::fs::write(&metadata_path, "broken").unwrap();
        std::fs::write(&backup_path, expected.to_string()).unwrap();
        save_subscription_interval_raw(&paths, "sub.yaml", 120, None).unwrap();
        let recovered: serde_json::Value =
            serde_json::from_slice(&std::fs::read(metadata_path).unwrap()).unwrap();
        assert_eq!(
            recovered["configs"]["sub.yaml"]["auto_update_interval"],
            120
        );
        assert_eq!(
            recovered["configs"]["sub.yaml"]["url"],
            "unreadable-ciphertext"
        );
        assert!(!backup_path.exists());
    }

    #[test]
    fn interval_retry_retires_a_backup_beside_a_valid_primary() {
        let dir = tempfile::tempdir().unwrap();
        let paths = crate::core_manager::AppPaths {
            app_data_dir: dir.path().to_path_buf(),
            core_dir: dir.path().to_path_buf(),
            profiles_dir: dir.path().to_path_buf(),
        };
        let primary = dir.path().join("metadata.json");
        let backup = dir.path().join("metadata.json.bak");
        std::fs::write(
            &primary,
            r#"{"configs":{"sub.yaml":{"auto_update_interval":120}}}"#,
        )
        .unwrap();
        std::fs::write(
            &backup,
            r#"{"configs":{"sub.yaml":{"auto_update_interval":60}}}"#,
        )
        .unwrap();
        save_subscription_interval_raw(&paths, "sub.yaml", 120, None).unwrap();
        assert!(!backup.exists());
        std::fs::write(&primary, "broken").unwrap();
        assert!(read_deletion_metadata(&paths).is_err());
    }

    #[test]
    fn interval_save_succeeds_when_backup_cleanup_is_unavailable() {
        let dir = tempfile::tempdir().unwrap();
        let paths = crate::core_manager::AppPaths {
            app_data_dir: dir.path().to_path_buf(),
            core_dir: dir.path().to_path_buf(),
            profiles_dir: dir.path().to_path_buf(),
        };
        let primary = dir.path().join("metadata.json");
        std::fs::write(&primary, r#"{"configs":{"sub.yaml":{}}}"#).unwrap();
        std::fs::create_dir(dir.path().join("metadata.json.bak")).unwrap();
        save_subscription_interval_raw(&paths, "sub.yaml", 120, None).unwrap();
        let saved = super::super::crypto::load_metadata(&paths);
        assert_eq!(saved.configs["sub.yaml"].auto_update_interval, Some(120));
    }

    #[test]
    fn interval_save_recovers_all_records_when_only_backup_exists() {
        let dir = tempfile::tempdir().unwrap();
        let paths = crate::core_manager::AppPaths {
            app_data_dir: dir.path().to_path_buf(),
            core_dir: dir.path().to_path_buf(),
            profiles_dir: dir.path().to_path_buf(),
        };
        let backup = dir.path().join("metadata.json.bak");
        let original = r#"{"configs":{"first.yaml":{},"other.yaml":{"url":"opaque-ciphertext"}}}"#;
        std::fs::write(&backup, original).unwrap();
        save_subscription_interval_raw(&paths, "first.yaml", 120, None).unwrap();
        let (saved, recovered) = read_deletion_metadata(&paths).unwrap().unwrap();
        assert!(!recovered);
        assert_eq!(saved["configs"]["other.yaml"]["url"], "opaque-ciphertext");
        assert_eq!(saved["configs"]["first.yaml"]["auto_update_interval"], 120);
        assert!(!backup.exists());
    }

    #[test]
    fn profile_kernel_url_edit_rejects_unknown_family_and_preserves_both_records() {
        let dir = tempfile::tempdir().unwrap();
        let paths = crate::core_manager::AppPaths {
            app_data_dir: dir.path().to_path_buf(),
            core_dir: dir.path().to_path_buf(),
            profiles_dir: dir.path().to_path_buf(),
        };
        let primary = dir.path().join("metadata.json");
        let backup = dir.path().join("metadata.json.bak");
        let original = r#"{"future":7,"configs":{"a.yaml":{"kernel":"singbox","url":"opaque"},"b.yaml":{"user_agent":"ua","auto_update_interval":60,"extra":true}}}"#;
        let _guard = lock_metadata();
        fs::write(&primary, original).unwrap();
        let next = "https://example.org/private";
        for fallback in [None, Some(r#"{"configs":{}}"#)] {
            if let Some(doc) = fallback {
                fs::write(&backup, doc).unwrap();
            }
            assert!(save_subscription_url_raw(&paths, "b.yaml", next).is_err());
            assert!(super::super::crypto::load_metadata_strict(&paths).is_err());
            assert_eq!(fs::read_to_string(&primary).unwrap(), original);
            assert_eq!(fs::read_to_string(&backup).ok().as_deref(), fallback);
        }
        let valid = original.replace("singbox", zephyr_kernel::KernelKind::SingBox.id());
        fs::write(&primary, &valid).unwrap();
        save_subscription_url_raw(&paths, "b.yaml", next).unwrap();
        let (mut saved, _) = read_deletion_metadata(&paths).unwrap().unwrap();
        let url = saved["configs"]["b.yaml"]
            .as_object_mut()
            .unwrap()
            .remove("url")
            .unwrap();
        assert_ne!(url, next);
        assert_eq!(
            super::super::crypto::deobfuscate_string(url.as_str().unwrap()).unwrap(),
            next
        );
        assert_eq!(
            saved,
            serde_json::from_str::<serde_json::Value>(&valid).unwrap()
        );
    }

    #[test]
    fn raw_metadata_field_update_preserves_other_ciphertext_and_rejects_corrupt_file() {
        let dir = tempfile::tempdir().unwrap();
        let paths = crate::core_manager::AppPaths {
            app_data_dir: dir.path().to_path_buf(),
            core_dir: dir.path().to_path_buf(),
            profiles_dir: dir.path().to_path_buf(),
        };
        let meta_path = dir.path().join("metadata.json");
        let original = r#"{"configs":{"target.yaml":{"url":"target-ciphertext","user_agent":"ua/1"},"other.yaml":{"url":"unreadable-ciphertext","future":true}}}"#;
        std::fs::write(&meta_path, original).unwrap();

        save_subscription_metadata_field_raw(
            &paths,
            "target.yaml",
            "allow_private_network",
            serde_json::json!(true),
            None,
            "Private-network setting",
        )
        .unwrap();

        let (saved, _) = read_deletion_metadata(&paths).unwrap().unwrap();
        assert_eq!(
            saved["configs"]["target.yaml"]["allow_private_network"],
            true
        );
        assert_eq!(saved["configs"]["target.yaml"]["url"], "target-ciphertext");
        assert_eq!(saved["configs"]["target.yaml"]["user_agent"], "ua/1");
        assert_eq!(
            saved["configs"]["other.yaml"]["url"],
            "unreadable-ciphertext"
        );
        assert_eq!(saved["configs"]["other.yaml"]["future"], true);

        // Unreadable metadata must fail rather than overwrite with defaults.
        std::fs::write(&meta_path, "{corrupt json").unwrap();
        let err = save_subscription_metadata_field_raw(
            &paths,
            "target.yaml",
            "allow_private_network",
            serde_json::json!(false),
            None,
            "Private-network setting",
        );
        assert!(err.is_err());
        assert_eq!(
            std::fs::read_to_string(&meta_path).unwrap(),
            "{corrupt json"
        );
    }

    #[test]
    fn raw_metadata_rename_preserves_unrelated_secrets_and_unknown_fields() {
        let dir = tempfile::tempdir().unwrap();
        let paths = crate::core_manager::AppPaths {
            app_data_dir: dir.path().to_path_buf(),
            core_dir: dir.path().to_path_buf(),
            profiles_dir: dir.path().to_path_buf(),
        };
        let path = dir.path().join("metadata.json");
        let original = r#"{"future":7,"configs":{"other.yaml":{"url":"https://legacy.invalid/sub","future":[1]},"old.yaml":{"url":"unreadable-ciphertext","future":2}}}"#;
        std::fs::write(&path, original).unwrap();
        rename_metadata_raw(
            &paths,
            "local.yaml",
            "local.yaml",
            "local",
            "new-local.yaml",
        )
        .unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        std::fs::write(dir.path().join("metadata.json.bak"), original).unwrap();
        rename_metadata_raw(&paths, "old.yaml", "old.yaml", "old", "new.yaml").unwrap();
        let saved: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let mut expected: serde_json::Value = serde_json::from_str(original).unwrap();
        let entry = expected["configs"]
            .as_object_mut()
            .unwrap()
            .remove("old.yaml")
            .unwrap();
        expected["configs"]["new.yaml"] = entry;
        assert_eq!(saved, expected);
        assert!(!dir.path().join("metadata.json.bak").exists());
    }

    #[test]
    fn deletion_metadata_preflight_requires_a_compatible_primary_or_backup() {
        let dir = tempfile::tempdir().unwrap();
        let paths = crate::core_manager::AppPaths {
            app_data_dir: dir.path().to_path_buf(),
            core_dir: dir.path().to_path_buf(),
            profiles_dir: dir.path().to_path_buf(),
        };
        let _guard = lock_metadata();
        assert!(read_deletion_metadata(&paths).unwrap().is_none());
        let incompatible = serde_json::json!({"configs": {"keep.yaml": {"url": 42}}});
        std::fs::write(dir.path().join("metadata.json"), incompatible.to_string()).unwrap();
        assert!(read_deletion_metadata(&paths).is_err());
        std::fs::write(dir.path().join("metadata.json.bak"), "broken backup").unwrap();
        assert!(read_deletion_metadata(&paths).is_err());
        let valid = serde_json::json!({"configs": {"keep.yaml": {"future": 42}}});
        std::fs::write(dir.path().join("metadata.json.bak"), valid.to_string()).unwrap();
        let (document, recovered_backup) = read_deletion_metadata(&paths).unwrap().unwrap();
        assert!(recovered_backup);
        assert_eq!(document, valid);
        // Preflight does not rewrite the primary or consume its recovery copy.
        assert_eq!(
            std::fs::read_to_string(dir.path().join("metadata.json")).unwrap(),
            incompatible.to_string()
        );
        assert!(dir.path().join("metadata.json.bak").exists());
        std::fs::write(dir.path().join("metadata.json"), [0xff, 0xfe]).unwrap();
        let (recovered_document, recovered_invalid_utf8) =
            read_deletion_metadata(&paths).unwrap().unwrap();
        assert!(recovered_invalid_utf8);
        assert_eq!(recovered_document, valid);
        let typed = super::super::crypto::load_metadata(&paths);
        assert!(typed.configs.contains_key("keep.yaml"));
    }

    #[test]
    fn deletion_preserves_unrelated_raw_metadata_and_legacy_secrets() {
        let dir = tempfile::tempdir().unwrap();
        let paths = crate::core_manager::AppPaths {
            app_data_dir: dir.path().to_path_buf(),
            core_dir: dir.path().to_path_buf(),
            profiles_dir: dir.path().to_path_buf(),
        };
        let metadata_path = dir.path().join("metadata.json");
        let original = serde_json::json!({
            "future": {"version": 3},
            "configs": {
                "local.yaml": {"future": true},
                "legacy.yaml": {"url": "https://example.com/legacy", "future": [1, 2]},
                "opaque.yaml": {"url": "djI6opaque-ciphertext", "sub_info": "legacy-opaque"}
            }
        });
        std::fs::write(&metadata_path, original.to_string()).unwrap();
        let backup_path = dir.path().join("metadata.json.bak");
        std::fs::write(&backup_path, original.to_string()).unwrap();
        remove_deleted_metadata(&paths, &["local.yaml".to_owned()]).unwrap();
        assert!(!backup_path.exists());
        let saved: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&metadata_path).unwrap()).unwrap();
        assert!(saved["configs"].get("local.yaml").is_none());
        assert_eq!(saved["future"], original["future"]);
        assert_eq!(
            saved["configs"]["legacy.yaml"],
            original["configs"]["legacy.yaml"]
        );
        assert_eq!(
            saved["configs"]["opaque.yaml"],
            original["configs"]["opaque.yaml"]
        );
        std::fs::write(&metadata_path, "broken metadata").unwrap();
        std::fs::write(&backup_path, original.to_string()).unwrap();
        remove_deleted_metadata(&paths, &["local.yaml".to_owned()]).unwrap();
        let recovered: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&metadata_path).unwrap()).unwrap();
        assert_eq!(recovered, saved);
        assert!(!backup_path.exists());
        let incompatible = serde_json::json!({"configs": {
            "local.yaml": {}, "keep.yaml": {"url": 42}
        }});
        std::fs::write(&metadata_path, incompatible.to_string()).unwrap();
        std::fs::write(&backup_path, original.to_string()).unwrap();
        remove_deleted_metadata(&paths, &["local.yaml".to_owned()]).unwrap();
        let compatible: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&metadata_path).unwrap()).unwrap();
        assert_eq!(compatible, saved);
        assert!(!load_metadata(&paths).configs.contains_key("local.yaml"));
        assert!(!backup_path.exists());
    }

    #[test]
    fn test_remove_deleted_metadata_keeps_surviving_case_variant() {
        let unique = format!("zephyr_test_del_meta_{}", std::process::id());
        let dir = std::env::temp_dir().join(&unique);
        std::fs::create_dir_all(&dir).unwrap();
        // `foo.yaml` is the deleted file (absent); `FOO.yaml` survives
        // as a distinct file on a case-sensitive filesystem; `bar.yaml`
        // is unrelated.
        std::fs::write(dir.join("FOO.yaml"), "port: 7890\n").unwrap();
        std::fs::write(dir.join("bar.yaml"), "port: 7891\n").unwrap();
        std::fs::write(
            dir.join("metadata.json"),
            r#"{"configs": {"foo.yaml": {"url": "https://example.com/a"}, "FOO.yaml": {"url": "https://example.com/b"}, "bar.yaml": {}}}"#,
        )
        .unwrap();
        let paths = crate::core_manager::AppPaths {
            app_data_dir: dir.clone(),
            core_dir: dir.clone(),
            profiles_dir: dir.clone(),
        };
        remove_deleted_metadata(&paths, &["foo.yaml".to_owned()]).unwrap();
        let meta = load_metadata(&paths);
        assert!(!meta.configs.contains_key("foo.yaml"));
        assert!(meta.configs.contains_key("FOO.yaml"));
        assert!(meta.configs.contains_key("bar.yaml"));

        // Alias case: a differently-cased key whose file is gone names
        // the deleted file and goes too. Remove the surviving `FOO.yaml`
        // first: on a case-insensitive volume `Foo.yaml` resolves to
        // it, so the key would (correctly) be kept while the file lives.
        std::fs::remove_file(dir.join("FOO.yaml")).unwrap();
        std::fs::write(
            dir.join("metadata.json"),
            r#"{"configs": {"foo.yaml": {}, "Foo.yaml": {}}}"#,
        )
        .unwrap();
        remove_deleted_metadata(&paths, &["foo.yaml".to_owned()]).unwrap();
        let meta = load_metadata(&paths);
        assert!(!meta.configs.contains_key("foo.yaml"));
        assert!(!meta.configs.contains_key("Foo.yaml"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_remove_deleted_metadata_nfc_nfd_key() {
        // A metadata key stored in decomposed form names the deleted
        // file: lowercase alone cannot see that it matches the
        // composed name, so without NFC normalization the key would
        // survive as an orphan. The file itself is gone, so the key
        // goes. (The orphaning only bites on normalization-insensitive
        // volumes, but the normalization is a pure string comparison
        // and runs everywhere.)
        let unique = format!("zephyr_test_del_meta_norm_{}", std::process::id());
        let dir = std::env::temp_dir().join(&unique);
        std::fs::create_dir_all(&dir).unwrap();
        let decomposed = "e\u{301}.yaml";
        let composed = "\u{e9}.yaml";
        std::fs::write(
            dir.join("metadata.json"),
            [
                "{\"configs\": {\"",
                decomposed,
                "\": {\"url\": \"https://example.com/a\"}}}",
            ]
            .concat(),
        )
        .unwrap();
        let paths = crate::core_manager::AppPaths {
            app_data_dir: dir.clone(),
            core_dir: dir.clone(),
            profiles_dir: dir.clone(),
        };
        remove_deleted_metadata(&paths, &[composed.to_owned()]).unwrap();
        let meta = load_metadata(&paths);
        assert!(!meta.configs.contains_key(decomposed));

        let _ = std::fs::remove_dir_all(&dir);
    }

    // Normalization-insensitive volumes only (macOS): a composed
    // request resolves to a decomposed stored spelling. On Linux the
    // two forms are distinct files, so this cannot be exercised there.
    #[test]
    #[cfg(target_os = "macos")]
    fn test_actual_entry_name_unicode_normalization() {
        let unique = format!("zephyr_test_entry_norm_{}", std::process::id());
        let dir = std::env::temp_dir().join(&unique);
        std::fs::create_dir_all(&dir).unwrap();
        // Stored decomposed (e + combining acute), requested composed (é).
        let decomposed = "e\u{301}.yaml";
        let composed = "\u{e9}.yaml";
        std::fs::write(dir.join(decomposed), "port: 7890\n").unwrap();
        assert_eq!(actual_entry_name(&dir, composed), decomposed);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    #[cfg(unix)]
    fn test_actual_entry_name_nfd_symlink() {
        // A live symlink stored in NFC, requested in NFD: the
        // normalization fallback must resolve it to the stored
        // spelling, or the scheduler groups the two spellings
        // separately and downloads the same link twice. On a
        // normalization-sensitive volume (Linux) the NFD request
        // names no file at all, so it comes back as requested.
        let unique = format!("zephyr_test_entry_nfd_link_{}", std::process::id());
        let dir = std::env::temp_dir().join(&unique);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("target.yaml"), "port: 7890\n").unwrap();
        let composed = "\u{e9}.yaml";
        let decomposed = "e\u{301}.yaml";
        std::os::unix::fs::symlink(dir.join("target.yaml"), dir.join(composed)).unwrap();
        let resolves = dir.join(decomposed).symlink_metadata().is_ok();
        assert_eq!(
            actual_entry_name(&dir, decomposed),
            if resolves { composed } else { decomposed }
        );
        assert_eq!(actual_entry_name(&dir, composed), composed);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_migrate_settings_keys_for_rename_nfd_key() {
        // A settings key stored in decomposed form for a file renamed
        // away in composed form: the alias scan must see the two as
        // one name, or the key stays attached to the vanished
        // filename. No file on disk by either spelling, so the alias
        // counts.
        let unique = format!("zephyr_test_migrate_nfd_{}", std::process::id());
        let dir = std::env::temp_dir().join(&unique);
        std::fs::create_dir_all(&dir).unwrap();
        let decomposed = "e\u{301}.yaml";
        let composed = "\u{e9}.yaml";
        let mut map: std::collections::HashMap<String, String> = std::collections::HashMap::new();
        map.insert(decomposed.to_owned(), "node-a".to_owned());
        let changed =
            migrate_settings_keys_for_rename(&mut map, &dir, &[composed.to_owned()], "new.yaml");
        assert!(changed);
        assert_eq!(map.get("new.yaml").map(String::as_str), Some("node-a"));
        assert!(!map.contains_key(decomposed));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_is_same_config_name_nfd_value() {
        // An NFD `last_config` against an NFC stored name: the two
        // name one file, so the reference is dangling once it is
        // gone. No files on disk, so the absence check passes
        // either way.
        let unique = format!("zephyr_test_same_config_nfd_{}", std::process::id());
        let dir = std::env::temp_dir().join(&unique);
        std::fs::create_dir_all(&dir).unwrap();
        let decomposed = "e\u{301}.yaml";
        let composed = "\u{e9}.yaml";
        assert!(is_same_config_name(&dir, decomposed, composed));
        assert!(is_same_config_name(&dir, composed, decomposed));
        // A different stem still does not match.
        assert!(!is_same_config_name(&dir, "other.yaml", composed));

        let _ = std::fs::remove_dir_all(&dir);
    }
}

// ── Log Folder & Export ──────────────────────────────────────────────────────

#[tauri::command]
#[allow(clippy::needless_pass_by_value)]
pub fn open_log_folder(app: AppHandle) -> Result<String, String> {
    let paths = ensure_app_storage(&app)?;
    let logs_dir = paths.app_data_dir.join("logs");
    fs::create_dir_all(&logs_dir).map_err(|e| format!("Failed to create logs dir: {e}"))?;

    tauri_plugin_opener::open_path(&logs_dir, None::<&str>)
        .map_err(|e| format!("Failed to open log folder: {e}"))?;

    Ok(logs_dir.to_string_lossy().into_owned())
}

#[tauri::command]
#[allow(clippy::needless_pass_by_value)]
pub async fn export_logs(
    app: AppHandle,
    log_type: String,
    from_date: String,
    to_date: String,
    level: Option<String>,
) -> Result<(), String> {
    let base = ensure_app_storage(&app)?.app_data_dir;
    let summary = tokio::task::spawn_blocking(move || {
        super::log_export::Summary::collect(
            &base,
            &log_type,
            &from_date,
            &to_date,
            level.as_deref(),
        )
    })
    .await
    .map_err(|_error| "Log summary task failed")??;

    // Use dialog to pick save location (async via oneshot channel)
    let (tx, rx) = tokio::sync::oneshot::channel();
    app.dialog()
        .file()
        .add_filter("ZIP", &["zip"])
        .set_file_name("zephyr-diagnostics.zip")
        .save_file(move |path| {
            let _ = tx.send(path);
        });
    let file_path = rx
        .await
        .map_err(|_e| "Dialog cancelled".to_owned())?
        .ok_or_else(|| "Export cancelled".to_owned())?;

    let save_path = file_path
        .as_path()
        .ok_or_else(|| "Invalid save path".to_owned())?
        .to_path_buf();

    tokio::task::spawn_blocking(move || summary.save(&save_path))
        .await
        .map_err(|_error| "Log export task failed")?
        .map_err(|_error| "Could not save diagnostic summary".to_owned())
}
