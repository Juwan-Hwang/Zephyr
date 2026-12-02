//! Override module — persistence layer.
//!
//! All meta.json mutations (`create_item`, `update_item`,
//! `delete_item`, `reorder_items`) are serialized through a global `Mutex`
//! to prevent race conditions when multiple Tauri commands run concurrently
//! on the thread pool.

use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::sync::Mutex;

use crate::core_manager::write_file_secure;
use crate::prism::overrides::overrides_model::{
    OverrideExt, OverrideItem, OverrideLog, OverrideMeta,
};
use crate::prism::types::validate_override_id;
use crate::prism::PrismState;

/// Global mutex that serializes all meta.json read-modify-write operations.
/// This prevents race conditions when concurrent Tauri commands (e.g. toggling
/// two overrides simultaneously) both read the same stale meta.json.
static META_LOCK: Mutex<()> = Mutex::new(());

type ContentVersion = std::sync::Arc<std::sync::atomic::AtomicU64>;
type ContentVersions =
    std::collections::BTreeMap<PathBuf, std::sync::Weak<std::sync::atomic::AtomicU64>>;
static CONTENT_VERSIONS: Mutex<ContentVersions> = Mutex::new(std::collections::BTreeMap::new());

/// Only in-flight refreshes retain counters; ordinary writes leave no registry history.
pub(crate) fn watch_content_version(path: &std::path::Path) -> ContentVersion {
    let mut versions = CONTENT_VERSIONS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    versions.retain(|_, version| version.strong_count() > 0);
    if let Some(version) = versions.get(path).and_then(std::sync::Weak::upgrade) {
        return version;
    }
    let version = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
    versions.insert(path.to_path_buf(), std::sync::Arc::downgrade(&version));
    version
}

fn note_content_write(path: &std::path::Path) {
    let mut versions = CONTENT_VERSIONS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    versions.retain(|_, version| version.strong_count() > 0);
    if let Some(version) = versions.get(path).and_then(std::sync::Weak::upgrade) {
        version.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }
}

/// Acquire the meta lock, returning a guard on success.
fn acquire_meta_lock() -> Result<std::sync::MutexGuard<'static, ()>, String> {
    META_LOCK
        .lock()
        .map_err(|e| format!("Meta lock poisoned: {e}"))
}

/// Return the overrides directory, creating it if needed.
pub(crate) fn overrides_dir(state: &PrismState) -> Result<PathBuf, String> {
    state.get_overrides_dir()
}

fn meta_path(state: &PrismState) -> Result<PathBuf, String> {
    Ok(overrides_dir(state)?.join("meta.json"))
}

// ===========================================================================
// Meta CRUD
// ===========================================================================

/// Load all override items from meta.json.
pub fn load_meta(state: &PrismState) -> Result<OverrideMeta, String> {
    let _guard = acquire_meta_lock()?;
    load_meta_inner(state)
}

/// Save meta to meta.json.
pub fn save_meta(state: &PrismState, meta: &OverrideMeta) -> Result<(), String> {
    let _guard = acquire_meta_lock()?;
    save_meta_inner(state, meta)
}

/// Update removal tracking without overwriting concurrent metadata fields.
pub(crate) fn set_pending_removals(
    state: &PrismState,
    ids: &[String],
    pending: bool,
) -> Result<(), String> {
    if ids.is_empty() {
        return Ok(());
    }
    let _guard = acquire_meta_lock()?;
    let mut meta = load_meta_inner(state)?;
    let mut changed = false;
    for item in &mut meta.items {
        if ids.contains(&item.id) && item.pending_removal != pending {
            item.pending_removal = pending;
            changed = true;
        }
    }
    if changed {
        // Clearing `pending_removal` (`pending == false`) is post-rebuild
        // bookkeeping after the removal was already applied; it must not bump
        // `PRISM_INPUT_GENERATION` and block that rebuild from confirming.
        if pending {
            save_meta_inner(state, &meta)?;
        } else {
            save_meta_file(state, &meta)?;
        }
    }
    Ok(())
}

/// Load a single override item by ID.
pub fn load_item(state: &PrismState, id: &str) -> Result<OverrideItem, String> {
    validate_override_id(id)?;
    let meta = load_meta(state)?;
    meta.items
        .into_iter()
        .find(|i| i.id == id)
        .ok_or_else(|| format!("Override item not found: {id}"))
}

/// Create a new override item with an auto-assigned order atomically.
///
/// All reads and writes to meta.json happen within a single lock acquisition,
/// eliminating the order-assignment race condition between concurrent creates.
pub fn create_item(
    state: &PrismState,
    mut item: OverrideItem,
    content: &str,
) -> Result<OverrideItem, String> {
    let _guard = acquire_meta_lock()?;
    let mut meta = load_meta_inner(state)?;
    let content_path = overrides_dir(state)?.join(item.content_filename());
    // Use max existing order + 1 to avoid duplicates after deletions
    item.order = meta
        .items
        .iter()
        .map(|i| i.order)
        .max()
        .map_or(0, |m| m + 1);
    meta.items.push(item.clone());
    publish_new_override_content(&content_path, content, || save_meta_inner(state, &meta))?;
    Ok(item)
}

fn publish_new_override_content(
    path: &std::path::Path,
    content: &str,
    save_metadata: impl FnOnce() -> Result<(), String>,
) -> Result<(), String> {
    match fs::symlink_metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(format!("Failed to inspect new override content: {error}")),
        Ok(_) => return Err("Override content already exists; creation was not applied".to_owned()),
    }
    write_file_secure(path, content)
        .map_err(|error| format!("Failed to create content file: {error}"))?;
    if let Err(error) = save_metadata() {
        match fs::read_to_string(path) {
            Ok(current) if current == content => {}
            Err(missing) if missing.kind() == std::io::ErrorKind::NotFound => return Err(error),
            Ok(_) | Err(_) => {
                return Err(format!(
                    "{error}; unpublished override content changed or could not be inspected at {} and was retained",
                    path.display()
                ));
            }
        }
        return Err(match fs::remove_file(path) {
            Ok(()) => error,
            Err(cleanup) if cleanup.kind() == std::io::ErrorKind::NotFound => error,
            Err(cleanup) => format!(
                "{error}; failed to remove unpublished override content at {}: {cleanup}",
                path.display()
            ),
        });
    }
    Ok(())
}

/// Update specific fields of an existing override item atomically.
///
/// The `update_fn` closure is called with the mutable item while holding the lock,
/// so no other thread can read or write meta.json until the update is complete.
pub fn update_item<F>(
    state: &PrismState,
    id: &str,
    mut update_fn: F,
) -> Result<OverrideItem, String>
where
    F: FnMut(&mut OverrideItem) -> bool,
{
    validate_override_id(id)?;
    let _guard = acquire_meta_lock()?;
    let mut meta = load_meta_inner(state)?;
    let item = meta
        .items
        .iter_mut()
        .find(|i| i.id == id)
        .ok_or_else(|| format!("Override item not found: {id}"))?;
    // The closure returns false to abort (e.g. a validation failed):
    // nothing is saved, so a rejected update never rewrites meta.json.
    let proceed = update_fn(item);
    let updated = item.clone();
    if proceed {
        save_meta_inner(state, &meta)?;
    }
    Ok(updated)
}

/// Remove an override item and its content file.
///
/// This operation is atomic with respect to other meta.json mutations.
/// The entire operation (metadata removal + file deletion) is performed within
/// a single lock acquisition to prevent race conditions and ghost entries.
/// File deletion is best-effort; failures are logged but not returned as errors.
pub fn delete_item(state: &PrismState, id: &str) -> Result<(), String> {
    validate_override_id(id)?;
    let _guard = acquire_meta_lock()?;
    let mut meta = load_meta_inner(state)?;

    let pos = meta
        .items
        .iter()
        .position(|i| i.id == id)
        .ok_or_else(|| format!("Override item not found: {id}"))?;
    if meta.items.get(pos).is_some_and(|item| item.pending_removal) {
        return Err(
            "Override removal is still pending; retry Apply All before deleting this item"
                .to_owned(),
        );
    }
    let item = meta.items.remove(pos);

    // Persist updated metadata first — if this fails, files stay intact for retry
    save_meta_inner(state, &meta)?;

    // Delete files (best effort) after metadata is successfully updated
    let dir = overrides_dir(state)?;
    if let Err(e) = fs::remove_file(dir.join(item.content_filename())) {
        emit_warn!(
            Override,
            OVERRIDE_APPLY_FAILED,
            "Failed to delete content file: {e}"
        );
    }
    if let Err(e) = fs::remove_file(dir.join(item.log_filename())) {
        emit_warn!(
            Override,
            OVERRIDE_APPLY_FAILED,
            "Failed to delete log file: {e}"
        );
    }

    // Clean up generated Prism workspace patch file (best effort)
    if item.ext == OverrideExt::PrismYaml {
        match crate::prism::prism_data_dir(&state.app) {
            Ok(prism_dir) => {
                if let Err(e) = fs::remove_file(prism_dir.join(item.patch_filename())) {
                    emit_warn!(
                        Override,
                        OVERRIDE_APPLY_FAILED,
                        "Failed to delete Prism patch file: {e}"
                    );
                }
            }
            Err(e) => emit_warn!(
                Override,
                OVERRIDE_APPLY_FAILED,
                "Failed to get prism data dir for patch cleanup: {e}"
            ),
        }
    }

    Ok(())
}

/// Atomically reorder items: load, reorder, and save within a single lock.
pub fn reorder_items_atomic(state: &PrismState, ids: &[String]) -> Result<(), String> {
    let _guard = acquire_meta_lock()?;

    let mut meta = load_meta_inner(state)?;
    reorder_items_in_place(&mut meta, ids);
    save_meta_inner(state, &meta)
}

/// In-place reorder without lock (used by `reorder_items_atomic`).
fn reorder_items_in_place(meta: &mut OverrideMeta, ids: &[String]) {
    let old_items = std::mem::take(&mut meta.items);
    let mut items_map: HashMap<String, OverrideItem> =
        old_items.into_iter().map(|i| (i.id.clone(), i)).collect();
    let mut new_items = Vec::with_capacity(ids.len());

    for (order, id) in ids.iter().enumerate() {
        if let Some(mut item) = items_map.remove(id) {
            #[allow(clippy::cast_possible_truncation)]
            {
                item.order = order as u32;
            }
            new_items.push(item);
        }
    }

    // Append leftover items with unique sequential orders (sorted for determinism)
    let mut leftovers: Vec<_> = items_map.into_values().collect();
    leftovers.sort_by_key(|i| i.order);
    #[allow(clippy::cast_possible_truncation)]
    for (current_order, mut item) in (new_items.len() as u32..).zip(leftovers) {
        item.order = current_order;
        new_items.push(item);
    }

    meta.items = new_items;
}

/// Batch import override items with their content.
///
/// Validate metadata before publishing content, then retain the same lock
/// through the content writes and the ownership records they create.
///
/// # Arguments
/// * `items` - Vec of (`OverrideItem`, content) tuples. Items should have
///   all fields (global, `profile_ids`, enabled) pre-populated.
///
/// # Returns
/// Number of successfully imported items.
pub fn import_items_batch(
    state: &PrismState,
    items: Vec<(OverrideItem, String)>,
) -> Result<u32, String> {
    if items.is_empty() {
        return Ok(0);
    }
    let guard = acquire_meta_lock()?;
    let mut meta = load_meta_inner(state)?;

    // Phase 1: Write content files first (before metadata).
    // If any write fails, we skip that item and don't add it to meta,
    // avoiding broken state where UI shows an override with no content.
    let dir = overrides_dir(state)?;
    let mut valid_items: Vec<OverrideItem> = Vec::with_capacity(items.len());

    for (item, content) in &items {
        let path = dir.join(item.content_filename());
        match write_file_secure(&path, content) {
            Ok(_) => valid_items.push(item.clone()),
            Err(e) => {
                emit_error!(
                    Override,
                    OVERRIDE_APPLY_FAILED,
                    "[overrides] Failed to write content for '{}': {e}",
                    item.name
                );
            }
        }
    }

    if valid_items.is_empty() {
        return Ok(0);
    }

    // Phase 2: Publish ownership only for successfully written content.

    let start_order = meta
        .items
        .iter()
        .map(|i| i.order)
        .max()
        .map_or(0, |m| m + 1);

    for (item, order) in valid_items.iter_mut().zip(start_order..) {
        item.order = order;
        meta.items.push(item.clone());
    }

    save_meta_inner(state, &meta)?;
    drop(guard);

    Ok(u32::try_from(valid_items.len()).unwrap_or(u32::MAX))
}

// ===========================================================================
// Content file I/O
// ===========================================================================

/// Read the content file for an override item.
pub fn read_content(state: &PrismState, id: &str) -> Result<String, String> {
    let item = load_item(state, id)?;
    let dir = overrides_dir(state)?;
    let path = dir.join(item.content_filename());
    fs::read_to_string(&path).map_err(|e| format!("Failed to read content: {e}"))
}

/// Write content to an override item's content file.
///
/// Holds the `META_LOCK` throughout to prevent race conditions with concurrent
/// delete operations.
pub fn write_content(state: &PrismState, id: &str, content: &str) -> Result<(), String> {
    let _guard = acquire_meta_lock()?;
    let meta = load_meta_inner(state)?;
    let item = meta
        .items
        .iter()
        .find(|i| i.id == id)
        .ok_or_else(|| format!("Override item not found: {id}"))?;
    let dir = overrides_dir(state)?;
    let path = dir.join(item.content_filename());
    write_file_secure(&path, content).map_err(|e| format!("Failed to write content: {e}"))?;
    note_content_write(&path);
    crate::prism::host::clear_combined_rebuild_confirmed();
    Ok(())
}

// ===========================================================================
// Log persistence
// ===========================================================================

/// Save a log entry to an override item's log file (overwrites existing).
pub fn save_log(state: &PrismState, id: &str, log: &OverrideLog) -> Result<(), String> {
    validate_override_id(id)?;
    let dir = overrides_dir(state)?;
    let path = dir.join(format!("{id}.log.json"));
    let json = serde_json::to_string(log).map_err(|e| format!("Failed to serialize log: {e}"))?;
    write_file_secure(&path, &json).map_err(|e| format!("Failed to write log: {e}"))
}

/// Read the last execution log for an override item.
pub fn read_log(state: &PrismState, id: &str) -> Result<OverrideLog, String> {
    validate_override_id(id)?;
    let dir = overrides_dir(state)?;
    let path = dir.join(format!("{id}.log.json"));
    if !path.exists() {
        return Err("No log found".to_owned());
    }
    let content = fs::read_to_string(&path).map_err(|e| format!("Failed to read log: {e}"))?;
    serde_json::from_str(&content).map_err(|e| format!("Failed to parse log: {e}"))
}

/// Read only the `success` and `error` fields from the last execution log.
/// Cheaper than `read_log` as it does not allocate a vector of `LogEntry`.
/// Uses `BufReader` to stream the file instead of loading it entirely into memory.
pub fn read_log_status(state: &PrismState, id: &str) -> Result<(bool, Option<String>), String> {
    validate_override_id(id)?;
    let dir = overrides_dir(state)?;
    let path = dir.join(format!("{id}.log.json"));
    let file = match fs::File::open(&path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err("No log found".to_owned()),
        Err(e) => return Err(format!("Failed to open log: {e}")),
    };
    let reader = std::io::BufReader::new(file);
    #[derive(serde::Deserialize)]
    struct StatusOnly {
        success: bool,
        #[serde(default)]
        error: Option<String>,
    }
    let partial: StatusOnly =
        serde_json::from_reader(reader).map_err(|e| format!("Failed to parse log: {e}"))?;
    Ok((partial.success, partial.error))
}

// ===========================================================================
// Internal helpers (no locking — caller must hold META_LOCK)
// ===========================================================================

/// Load meta without acquiring the lock. Caller must already hold `META_LOCK`.
fn load_meta_inner(state: &PrismState) -> Result<OverrideMeta, String> {
    let path = meta_path(state)?;
    if !path.exists() {
        return Ok(OverrideMeta::default());
    }
    let content =
        fs::read_to_string(&path).map_err(|e| format!("Failed to read meta.json: {e}"))?;
    if content.trim().is_empty() {
        return Err(format!(
            "Override metadata is empty at {}. Restore this file from a backup before retrying; its ownership records cannot be safely reconstructed from an empty file. If no backup exists, follow the empty-metadata recovery procedure in override-system-guide.md before resetting anything.",
            path.display()
        ));
    }
    serde_json::from_str(&content).map_err(|e| format!("Failed to parse meta.json: {e}"))
}

/// Write `meta.json` directly without advancing `PRISM_INPUT_GENERATION`.
fn save_meta_file(state: &PrismState, meta: &OverrideMeta) -> Result<(), String> {
    let path = meta_path(state)?;
    let json =
        serde_json::to_string_pretty(meta).map_err(|e| format!("Failed to serialize meta: {e}"))?;
    write_file_secure(&path, &json).map_err(|e| format!("Failed to write meta.json: {e}"))
}

/// Save meta without acquiring the lock. Caller must already hold `META_LOCK`.
fn save_meta_inner(state: &PrismState, meta: &OverrideMeta) -> Result<(), String> {
    save_meta_file(state, meta)?;
    crate::prism::host::clear_combined_rebuild_confirmed();
    Ok(())
}

#[cfg(test)]
mod content_version_tests {
    use super::*;

    #[test]
    fn failed_creation_removes_only_its_new_content() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("new.js");
        let failure = publish_new_override_content(&path, "new content", || {
            Err("metadata save failed".to_owned())
        })
        .unwrap_err();
        assert_eq!(failure, "metadata save failed");
        assert!(!path.exists());
        fs::write(&path, "existing content").unwrap();
        assert!(publish_new_override_content(&path, "replacement", || Ok(())).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "existing content");
        fs::remove_file(&path).unwrap();
        let changed = publish_new_override_content(&path, "new content", || {
            fs::write(&path, "external change").unwrap();
            Err("metadata save failed".to_owned())
        })
        .unwrap_err();
        assert!(changed.contains("was retained"));
        assert_eq!(fs::read_to_string(&path).unwrap(), "external change");
        fs::remove_file(&path).unwrap();
        publish_new_override_content(&path, "committed content", || Ok(())).unwrap();
        assert_eq!(fs::read_to_string(path).unwrap(), "committed content");
    }

    #[test]
    fn refresh_versions_track_writes_even_when_original_bytes_return() {
        let directory = tempfile::tempdir().unwrap();
        let first = directory.path().join("first.js");
        let second = directory.path().join("second.js");
        let version = watch_content_version(&first);
        let other = watch_content_version(&second);
        let initial = version.load(std::sync::atomic::Ordering::SeqCst);
        assert_eq!(initial, 0);
        note_content_write(&first); // A -> B
        note_content_write(&first); // B -> A
        assert_ne!(version.load(std::sync::atomic::Ordering::SeqCst), initial);
        assert_eq!(other.load(std::sync::atomic::Ordering::SeqCst), 0);
        let same = watch_content_version(&first);
        assert!(std::sync::Arc::ptr_eq(&version, &same));
    }
}
