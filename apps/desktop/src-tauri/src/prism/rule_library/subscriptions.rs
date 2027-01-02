use super::{
    check_input_size, check_name_size, ensure_prism_ext, ensure_user_rule, fetch_url_content,
    generated_rule_files, normalize_to_prism_yaml, publish_rule_file, resolve_rule_path,
    resolve_rule_save_target, sanitize_filename, sanitize_rule_yaml, scan_rule_files,
    update_rule_file, PrismState, State,
};
use crate::core_manager::core::crypto::{read_profile_file, write_profile_file};
use crate::prism::types::{replace_policy_with_template, BUILTIN_POLICIES};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tauri::Manager as _;

static UPDATES: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
/// Files whose skipped scheduled refresh was already reported; cleared on success
/// so a file that keeps failing (a local edit, an offline source) warns once.
static REPORTED: std::sync::Mutex<Option<HashSet<String>>> = std::sync::Mutex::new(None);

#[derive(Serialize, Deserialize)]
struct Source {
    url: String,
    digest: String,
    checked: u64,
    hours: u64,
}

fn digest(text: &str) -> String {
    hex::encode(Sha256::digest(text.as_bytes()))
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

pub(super) fn metadata(dir: &Path, name: &str) -> PathBuf {
    dir.join(format!(".rule-{}.source", digest(name)))
}

async fn file_task<T: Send + 'static>(
    task: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    tokio::task::spawn_blocking(task)
        .await
        .map_err(|e| e.to_string())?
}

fn save(path: &Path, source: &Source) -> Result<(), String> {
    if !crate::core_manager::core::crypto::is_machine_key_persisted() {
        return Err("Cannot protect the rule subscription URL".into());
    }
    let data = serde_json::to_string(source).map_err(|e| e.to_string())?;
    write_profile_file(path, &data, true)
}

fn public_https(url: &str) -> Result<(), String> {
    let (_, _, private) = zephyr_core::config::subscription::validate_subscription_url_basic(url)?;
    let https = url
        .trim_start()
        .get(..8)
        .is_some_and(|scheme| scheme.eq_ignore_ascii_case("https://"));
    if private || !https {
        return Err("Rule subscriptions require public HTTPS".into());
    }
    Ok(())
}

/// Point `RULE-SET,<name>` references, including those inside logical rules,
/// at the renamed subscription providers. Other names are left alone.
fn rename_rule_sets(rule: &str, renamed: &HashMap<String, String>) -> String {
    const KEY: &str = "RULE-SET,";
    if renamed.is_empty() {
        return rule.to_owned();
    }
    let mut out = String::with_capacity(rule.len());
    let mut rest = rule;
    // ASCII uppercasing keeps byte offsets, so positions map back to `rest`.
    while let Some(at) = rest.to_ascii_uppercase().find(KEY) {
        let (head, tail) = rest.split_at(at + KEY.len());
        out.push_str(head);
        let (name, after) = tail.split_at(tail.find([',', ')']).unwrap_or(tail.len()));
        out.push_str(renamed.get(name.trim()).map_or(name, String::as_str));
        rest = after;
    }
    out.push_str(rest);
    out
}

// Accept a list or a rule-only document. Never merge arbitrary remote config
// fields (DNS, listeners, scripts, profile selectors) into a running profile.
fn parse_rules(raw: &str, url: &str) -> Result<String, String> {
    check_input_size(raw, "Rules")?;
    // A YAML list or a plain one-rule-per-line list takes the same
    // normalization as a one-time URL import.
    let mut doc = match serde_yaml::from_str::<serde_yaml::Value>(raw) {
        Ok(doc) if doc.is_mapping() => doc,
        _ => serde_yaml::from_str(&normalize_to_prism_yaml(raw))
            .map_err(|_error| "Invalid rule list")?,
    };
    let root = doc
        .as_mapping()
        .ok_or("Expected a rule list or rules document")?;
    if !root
        .keys()
        .all(|k| matches!(k.as_str(), Some("rules" | "rule-providers")))
    {
        return Err("Unexpected subscription field".into());
    }
    // Providers get names of their own, so a subscription never replaces a
    // same-named provider of the profile or of another subscription, and the
    // core chooses their cache path.
    let hash = digest(url);
    let prefix = format!("sub-{}-", hash.get(..8).unwrap_or(&hash));
    let mut renamed = HashMap::new();
    if let Some(section) = doc.get_mut("rule-providers") {
        let providers = section.as_mapping_mut().ok_or("Invalid providers")?;
        let mut isolated = serde_yaml::Mapping::new();
        for (key, mut provider) in std::mem::take(providers) {
            let name = key.as_str().ok_or("Invalid provider name")?;
            let map = provider.as_mapping_mut().ok_or("Invalid rule provider")?;
            if map.get("type").and_then(serde_yaml::Value::as_str) != Some("http")
                || !map.keys().all(|field| {
                    matches!(
                        field.as_str(),
                        Some("type" | "behavior" | "format" | "url" | "interval" | "path")
                    )
                })
            {
                return Err("Expected an HTTP rule provider".into());
            }
            public_https(
                map.get("url")
                    .and_then(serde_yaml::Value::as_str)
                    .ok_or("Missing provider URL")?,
            )?;
            map.remove("path");
            let isolated_name = format!("{prefix}{name}");
            renamed.insert(name.to_owned(), isolated_name.clone());
            isolated.insert(isolated_name.into(), provider);
        }
        *providers = isolated;
    }
    // Rule files are merged into the running profile, so a subscription may only
    // add rules. `$override` (or a bare list, which replaces like it) would drop
    // every rule the profile and other rule files contribute.
    let rules = doc.get("rules").ok_or("Missing rules")?;
    let (operation, sequence) = if let Some(map) = rules.as_mapping() {
        let mut entries = map.iter();
        match (entries.next(), entries.next()) {
            (Some((key, value)), None) => (
                match key.as_str() {
                    Some("$append") => "$append",
                    Some("$prepend") => "$prepend",
                    _ => return Err("Invalid rule operation".into()),
                },
                value.as_sequence(),
            ),
            _ => return Err("Invalid rule operation".into()),
        }
    } else {
        ("$append", rules.as_sequence())
    };
    let rows = sequence
        .ok_or("Missing rule list")?
        .iter()
        .map(|rule| {
            rule.as_str()
                .filter(|v| v.contains(',') && !v.contains(['\n', '\r']))
                .map(|v| {
                    rename_rule_sets(&replace_policy_with_template(v, BUILTIN_POLICIES), &renamed)
                })
        })
        .collect::<Option<Vec<_>>>()
        .filter(|rows| !rows.is_empty())
        .ok_or("Invalid or empty rule list")?;
    let mut operations = serde_yaml::Mapping::new();
    operations.insert(
        operation.into(),
        rows.into_iter().map(serde_yaml::Value::String).collect(),
    );
    *doc.get_mut("rules").ok_or("Missing rules")? = serde_yaml::Value::Mapping(operations);
    sanitize_rule_yaml(&serde_yaml::to_string(&doc).map_err(|e| e.to_string())?)
}

async fn download(state: &PrismState, url: &str) -> Result<String, String> {
    public_https(url)?;
    let raw = fetch_url_content(url, &state.app)
        .await
        .map_err(|_error| "Rule subscription download failed")?;
    parse_rules(&raw, url)
}

#[tauri::command]
pub async fn rule_subscribe(
    state: State<'_, PrismState>,
    url: String,
    name: String,
    hours: u64,
) -> Result<String, String> {
    check_name_size(&name, "Rule name")?;
    if !matches!(hours, 0 | 12 | 24 | 72) {
        return Err("Unsupported update interval".into());
    }
    state.check_rate_limit("rule_import_url")?;
    let filename = ensure_prism_ext(&sanitize_filename(&name)?);
    let content = download(&state, &url).await?;
    let source = Source {
        url,
        hours,
        digest: digest(&content),
        checked: now(),
    };
    let _guard = UPDATES.lock().await;
    let dir = state.get_prism_workspace()?;
    let path = metadata(&dir, &filename);
    let rule_path = dir.join(&filename);
    let taken = format!("Rule file '{filename}' already exists");
    let published_path = file_task(move || {
        // Same lock as delete and rename. A record left without its rule file
        // (removed outside the app) has no list entry to detach it, so a new
        // subscription under that free name replaces it.
        let _files = super::lock_rule_files()?;
        if super::name_taken(&rule_path)? {
            return Err(taken);
        }
        save(&path, &source)?;
        Ok(path)
    })
    .await?;
    let result = publish_rule_file(state.app.clone(), filename, content).await;
    if result.is_err() {
        let _ = tokio::fs::remove_file(published_path).await;
    }
    result
}

fn read_source(path: &Path) -> Result<Source, String> {
    if path.is_symlink() {
        return Err("Invalid subscription link".into());
    }
    serde_json::from_str(&read_profile_file(path)?)
        .map_err(|_error| "Invalid rule subscription".into())
}

pub(super) fn interval(dir: &Path, filename: &str) -> Option<u64> {
    let path = metadata(dir, filename);
    if !path.is_file() {
        return None;
    }
    // Keep the detach action available even if the machine key was lost.
    Some(read_source(&path).map_or(0, |s| s.hours))
}

#[tauri::command]
pub async fn rule_set_interval(
    state: State<'_, PrismState>,
    filename: String,
    hours: u64,
) -> Result<(), String> {
    if !matches!(hours, 0 | 12 | 24 | 72) {
        return Err("Unsupported update interval".into());
    }
    let _guard = UPDATES.lock().await;
    let dir = state.get_prism_workspace()?;
    resolve_rule_path(&dir, &filename)?;
    let path = metadata(&dir, &filename);
    file_task(move || {
        let mut source = read_source(&path)?;
        source.hours = hours;
        save_if_subscribed(&path, &source)
    })
    .await
}

#[tauri::command]
pub async fn rule_unsubscribe(
    state: State<'_, PrismState>,
    filename: String,
) -> Result<(), String> {
    let _guard = UPDATES.lock().await;
    let dir = state.get_prism_workspace()?;
    resolve_rule_path(&dir, &filename)?;
    tokio::fs::remove_file(metadata(&dir, &filename))
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn rule_refresh(state: State<'_, PrismState>, filename: String) -> Result<(), String> {
    state.check_rate_limit("rule_import_url")?;
    refresh(&state, &filename, true).await
}

const fn due(source: &Source, time: u64) -> bool {
    source.hours != 0
        && (source.checked > time
            || time.saturating_sub(source.checked) >= source.hours.saturating_mul(3600))
}

/// Save metadata only while the subscription still exists. `rule_delete` removes
/// the metadata under the same rule-file lock, so a refresh or interval change
/// that races a deletion cannot recreate it for a later same-name rule.
fn save_if_subscribed(path: &Path, source: &Source) -> Result<(), String> {
    let _files = super::lock_rule_files()?;
    if !path.is_file() {
        return Err("Subscription removed".into());
    }
    save(path, source)
}

/// Rebuild the running config from the clean profile so rules a new revision
/// dropped leave it: an incremental apply only adds rules. A stopped core has
/// nothing to reload, so the saved file counts as published and takes effect
/// at the next start.
async fn rebuild_rules(app: &tauri::AppHandle) -> bool {
    crate::prism::prism_rebuild(app.state::<PrismState>(), None, Some(true))
        .await
        .is_ok_and(|result| {
            let reloaded = result
                .get("hot_reload_success")
                .or_else(|| result.pointer("/status/hot_reload_success"))
                .and_then(serde_json::Value::as_bool);
            reloaded == Some(true) || !crate::core_manager::core::subscription::is_core_running(app)
        })
}

async fn refresh(state: &PrismState, name: &str, manual: bool) -> Result<(), String> {
    let _guard = UPDATES.lock().await;
    let dir = state.get_prism_workspace()?;
    let path = resolve_rule_path(&dir, name)?;
    let meta = metadata(&dir, name);
    let read_path = meta.clone();
    let mut source = file_task(move || read_source(&read_path)).await?;
    if !matches!(source.hours, 0 | 12 | 24 | 72) {
        return Err("Invalid interval".into());
    }
    if !manual && !due(&source, now()) {
        return Ok(());
    }
    if tokio::fs::symlink_metadata(&path)
        .await
        .map_err(|e| e.to_string())?
        .is_symlink()
    {
        return Err("Invalid subscription link".into());
    }
    let before = tokio::fs::read_to_string(&path)
        .await
        .map_err(|e| e.to_string())?;
    if digest(&before) != source.digest {
        return Err("RULE_FILE_CHANGED: Local changes preserved".into());
    }
    let next = download(state, &source.url).await?;
    source.checked = now();
    if next == before {
        return file_task(move || save_if_subscribed(&meta, &source)).await;
    }

    let write = |from: String, to: String| {
        let app = state.app.clone();
        let filename = name.to_owned();
        tokio::task::spawn_blocking(move || {
            let _lock = crate::prism::pipeline::RUN_CONFIG_LOCK
                .lock()
                .map_err(|_error| "Config lock failed")?;
            let state = app.state::<PrismState>();
            let dir = state.get_prism_workspace()?;
            ensure_user_rule(&state, &filename)?;
            let path = resolve_rule_path(&dir, &filename)?;
            let target = resolve_rule_save_target(&path, &dir, &generated_rule_files(&state)?)?;
            update_rule_file(&target, &to, Some(&from))?;
            crate::prism::host::invalidate_rule_insert_cache();
            Ok::<(), String>(())
        })
    };
    write(before.clone(), next.clone())
        .await
        .map_err(|e| e.to_string())??;
    if rebuild_rules(&state.app).await {
        source.digest = digest(&next);
        if file_task(move || save_if_subscribed(&meta, &source))
            .await
            .is_ok()
        {
            return Ok(());
        }
    }
    // On either failed reload or failed metadata commit, compare and restore
    // the exact bytes we published. Never roll back over a concurrent edit.
    write(next, before).await.map_err(|e| e.to_string())??;
    if !rebuild_rules(&state.app).await {
        return Err("Previous file restored, reload not confirmed".into());
    }
    Err("Update could not be committed. Previous rules restored".into())
}

/// Report a skipped scheduled refresh once per file until it next succeeds.
fn note_refresh(filename: &str, result: &Result<(), String>) {
    let mut guard = REPORTED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let reported = guard.get_or_insert_with(HashSet::new);
    let first_failure = if result.is_ok() {
        reported.remove(filename);
        false
    } else {
        reported.insert(filename.to_owned())
    };
    drop(guard);
    if let (true, Err(error)) = (first_failure, result) {
        let reason = if error.starts_with("RULE_FILE_CHANGED") {
            "local changes"
        } else {
            "download or reload failure"
        };
        crate::emit_warn!(
            Prism,
            PRISM_RULE_SUBSCRIPTION_SKIPPED,
            "Rule subscription refresh skipped ({reason})"
        );
    }
}

pub(crate) fn start_rule_updates(app: tauri::AppHandle) {
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(Duration::from_secs(60)).await;
        loop {
            let state = app.state::<PrismState>();
            if let Ok(dir) = state.get_prism_workspace() {
                if let Ok(files) = file_task(move || {
                    let mut files = scan_rule_files(&dir)?;
                    files.retain(|f| f.enabled && metadata(&dir, &f.filename).is_file());
                    Ok(files)
                })
                .await
                {
                    for file in files {
                        let result = refresh(&state, &file.filename, false).await;
                        note_refresh(&file.filename, &result);
                    }
                }
            }
            tokio::time::sleep(Duration::from_secs(900)).await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    const URL: &str = "https://example.org/rules";
    #[test]
    fn rule_subscription_accepts_text_lists_and_isolates_providers() {
        let text = parse_rules(
            "# list\nDOMAIN,a.example,Proxy\nDOMAIN,b.example,DIRECT\n",
            URL,
        )
        .unwrap();
        assert!(
            text.contains("DOMAIN,a.example,{{proxy}}") && text.contains("DOMAIN,b.example,DIRECT")
        );
        let doc = "rule-providers:\n  ads: {type: http, behavior: domain, url: 'https://example.org/ads.yaml', path: /etc/x}\nrules:\n  - RULE-SET,ads,REJECT\n  - AND,((RULE-SET,ads),(NETWORK,UDP)),REJECT\n  - RULE-SET,other,REJECT";
        let parsed = parse_rules(doc, URL).unwrap();
        let hash = digest(URL);
        let name = format!("sub-{}-ads", hash.get(..8).unwrap_or(&hash));
        assert!(!parsed.contains("/etc/x"));
        assert!(parsed.contains(&format!("{name}:")));
        assert!(parsed.contains(&format!("RULE-SET,{name},REJECT")));
        assert!(parsed.contains(&format!("(RULE-SET,{name})")));
        assert!(parsed.contains("RULE-SET,other,REJECT"));
    }
    #[test]
    fn rule_subscription_rejects_invalid_or_unrelated_fields() {
        for raw in [
            "rules: []",
            "rules: [broken]",
            "dns: {}\nrules: ['MATCH,DIRECT']",
            "<html>error</html>",
            "rule-providers: {x: {type: file}}\nrules: ['MATCH,DIRECT']",
            "rules: {$override: ['MATCH,DIRECT']}",
            "rules: {$append: ['MATCH,DIRECT'], $prepend: ['MATCH,DIRECT']}",
        ] {
            assert!(parse_rules(raw, URL).is_err());
        }
        assert!(public_https("http://example.org/a").is_err());
        assert!(public_https("https://127.0.0.1/a").is_err());
        assert!(public_https("HTTPS://example.org/a").is_ok());
    }
    #[test]
    fn rule_subscription_preserves_order_and_intervals() {
        let parsed = parse_rules(
            "rules:\n  - DOMAIN,example.org,DIRECT\n  - MATCH,Proxy",
            URL,
        )
        .unwrap();
        assert!(parsed.contains("$append") && !parsed.contains("$override"));
        assert!(parsed.contains("MATCH,{{proxy}}"));
        assert!(parsed.find("example.org") < parsed.find("MATCH"));
        let prepended = parse_rules("rules: {$prepend: ['DOMAIN,a.org,Proxy']}", URL).unwrap();
        assert!(prepended.contains("$prepend") && prepended.contains("DOMAIN,a.org,{{proxy}}"));
        let source = Source {
            checked: 10,
            hours: 12,
            url: String::new(),
            digest: digest(&parsed),
        };
        assert!(!due(&source, 43209));
        assert!(due(&source, 43210));
        assert!(due(&source, 1));
        assert_ne!(source.digest, digest("local edit"));
        let manual = Source { hours: 0, ..source };
        assert!(!due(&manual, u64::MAX));
        assert!(!due(&manual, 0));
    }
}
