//! Backup & restore system — transactional config export/import with manifest.
//!
//! ## Design
//!
//! **Export**: Collect `settings.json`, `run_config.yaml`, and all profile
//! YAMLs into a ZIP archive with a `manifest.json` containing checksums
//! and metadata. Reuses the zip-bomb detection logic from `updater.rs`
//! and path-traversal protection from `sanitizer.rs`.
//!
//! **Import**: Three-phase transactional flow:
//!   1. **Validate** — verify manifest, checksums, zip bomb, path traversal
//!   2. **Stage** — extract files to a staging directory
//!   3. **Commit** — atomically swap staged files into place; on any failure,
//!      roll back to the pre-import state
//!
//! ## Security
//!
//! - Zip bomb: max 200 MB uncompressed, max 200:1 compression ratio (same as updater)
//! - Path traversal: reject entries with `..`, absolute paths, null bytes, symlinks
//! - Manifest: SHA-256 checksum per file, version field for forward compatibility
//! - Atomicity: staging directory + rename swap, rollback on failure

use crate::core_manager::{ensure_app_storage, AppPaths};
use crate::SettingsState;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use std::fs;
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use tauri::{AppHandle, Manager as _};
use tauri_plugin_dialog::DialogExt as _;

// ── Constants ─────────────────────────────────────────────────────────────

/// Maximum total uncompressed size for a backup archive (200 MB).
const MAX_BACKUP_SIZE: u64 = 200 * 1024 * 1024;

/// Maximum compression ratio (uncompressed:compressed).
const MAX_COMPRESSION_RATIO: u64 = 200;

/// Current manifest format version.
const MANIFEST_VERSION: u32 = 1;

// ── Manifest ──────────────────────────────────────────────────────────────

/// Backup manifest — embedded as `manifest.json` inside the ZIP archive.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackupManifest {
    /// Manifest format version (for forward compatibility).
    pub version: u32,
    /// Zephyr app version that created the backup.
    pub app_version: String,
    /// ISO 8601 timestamp of when the backup was created.
    pub created_at: String,
    /// File entries with relative paths and SHA-256 checksums.
    pub files: Vec<ManifestEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ManifestEntry {
    /// Relative path within the archive (e.g., "settings.json", "profiles/my-sub.yaml").
    pub path: String,
    /// SHA-256 hex digest of the file content.
    pub sha256: String,
    /// Uncompressed file size in bytes.
    pub size: u64,
}

// ── Export ────────────────────────────────────────────────────────────────

/// Collect all files that should be included in a backup.
///
/// Returns a list of `(relative_path, absolute_path)` pairs.
fn collect_backup_files(paths: &AppPaths) -> Vec<(String, PathBuf)> {
    let mut files = Vec::new();

    // 1. settings.json
    let settings = paths.app_data_dir.join("settings.json");
    if settings.exists() {
        files.push(("settings.json".to_owned(), settings));
    }

    // 2. run_config.yaml (runtime config)
    let run_config = paths.core_dir.join("run_config.yaml");
    if run_config.exists() {
        files.push(("run_config.yaml".to_owned(), run_config));
    }

    // 3. All profile YAML files
    if paths.profiles_dir.exists() {
        if let Ok(entries) = fs::read_dir(&paths.profiles_dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_file() {
                    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
                        let ext_lower = ext.to_lowercase();
                        if ext_lower == "yaml" || ext_lower == "yml" {
                            if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                                files.push((format!("profiles/{name}"), path));
                            }
                        }
                    }
                }
            }
        }
    }

    // 4. Metadata file (subscription info, intervals, etc.)
    //    Lives in profiles_dir — same directory as the profile YAMLs,
    //    not in app_data_dir (see crypto.rs load_metadata/save_metadata).
    let metadata = paths.profiles_dir.join("metadata.json");
    if metadata.exists() {
        files.push(("metadata.json".to_owned(), metadata));
    }

    files
}

/// Compute SHA-256 hex digest of a file by streaming in 8 KiB chunks.
///
/// Streaming avoids loading the entire file into memory, preventing OOM
/// crashes when processing large configuration files.
fn sha256_file(path: &Path) -> Result<String, String> {
    let mut file = fs::File::open(path).map_err(|e| format!("Failed to open {path:?}: {e}"))?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 8192];
    loop {
        let n = file
            .read(&mut buffer)
            .map_err(|e| format!("Failed to read {path:?}: {e}"))?;
        if n == 0 {
            break;
        }
        hasher.update(buffer.get(..n).unwrap_or(&[]));
    }
    Ok(hex::encode(hasher.finalize()))
}

/// Export all user configuration to a ZIP file with a manifest.
///
/// The user selects the save location via a native file dialog.
/// Returns the path the file was saved to.
#[tauri::command]
pub async fn export_backup(app: AppHandle) -> Result<String, String> {
    let paths = ensure_app_storage(&app)?;

    // Collect backup files on a blocking thread to avoid blocking
    // the async executor with filesystem traversal.
    let paths_clone = paths.clone();
    let files = tokio::task::spawn_blocking(move || collect_backup_files(&paths_clone))
        .await
        .map_err(|e| format!("Failed to collect backup files: {e}"))?;

    if files.is_empty() {
        return Err("No configuration files found to backup".to_owned());
    }

    // Prompt user for save location
    let (tx, rx) = tokio::sync::oneshot::channel();
    app.dialog()
        .file()
        .add_filter("ZIP", &["zip"])
        .set_file_name("zephyr-backup.zip")
        .save_file(move |path| {
            let _ = tx.send(path);
        });
    let file_path = rx
        .await
        .map_err(|_rx| "Dialog cancelled".to_owned())?
        .ok_or_else(|| "Export cancelled".to_owned())?;

    let save_path = file_path
        .as_path()
        .ok_or_else(|| "Invalid save path".to_owned())?
        .to_path_buf();

    // Create the ZIP archive on a blocking thread — all synchronous I/O
    // (SHA-256 hashing, metadata, file reading) runs here to avoid
    // blocking the Tokio async executor.
    tokio::task::spawn_blocking(move || -> Result<String, String> {
        use zip::write::SimpleFileOptions;

        // Build manifest entries on the blocking thread
        let app_version = env!("CARGO_PKG_VERSION").to_owned();
        let created_at = chrono::Utc::now().to_rfc3339();

        let mut manifest_entries = Vec::with_capacity(files.len());
        for (rel_path, abs_path) in &files {
            let sha = sha256_file(abs_path)?;
            let size = fs::metadata(abs_path).map(|m| m.len()).unwrap_or(0);
            manifest_entries.push(ManifestEntry {
                path: rel_path.clone(),
                sha256: sha,
                size,
            });
        }

        let manifest = BackupManifest {
            version: MANIFEST_VERSION,
            app_version,
            created_at,
            files: manifest_entries,
        };

        let zip_file =
            fs::File::create(&save_path).map_err(|e| format!("Failed to create zip: {e}"))?;
        let zip_result = (|| -> Result<(), String> {
            let mut zip_writer = zip::ZipWriter::new(std::io::BufWriter::new(zip_file));
            let zip_options =
                SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);

            // Write manifest first
            let manifest_json = serde_json::to_string_pretty(&manifest)
                .map_err(|e| format!("Failed to serialize manifest: {e}"))?;
            zip_writer
                .start_file("manifest.json", zip_options)
                .map_err(|e| format!("Failed to write manifest: {e}"))?;
            zip_writer
                .write_all(manifest_json.as_bytes())
                .map_err(|e| format!("Failed to write manifest content: {e}"))?;

            // Write all files
            for (rel_path, abs_path) in &files {
                zip_writer
                    .start_file(rel_path.as_str(), zip_options)
                    .map_err(|e| format!("Failed to add {rel_path} to zip: {e}"))?;

                let mut file = fs::File::open(abs_path)
                    .map_err(|e| format!("Failed to open {abs_path:?}: {e}"))?;
                std::io::copy(&mut file, &mut zip_writer)
                    .map_err(|e| format!("Failed to copy {rel_path} to zip: {e}"))?;
            }

            let mut buffered_file = zip_writer
                .finish()
                .map_err(|e| format!("Failed to finalize zip: {e}"))?;
            buffered_file
                .flush()
                .map_err(|e| format!("Failed to flush zip buffer: {e}"))?;
            buffered_file
                .get_ref()
                .sync_all()
                .map_err(|e| format!("Failed to sync zip file to disk: {e}"))?;
            Ok(())
        })();
        if let Err(e) = zip_result {
            let _ = fs::remove_file(&save_path);
            return Err(e);
        }

        Ok(save_path.to_string_lossy().into_owned())
    })
    .await
    .map_err(|e| format!("Export task failed: {e}"))?
}

// ── Import ────────────────────────────────────────────────────────────────

/// Validate a path inside the archive — reject path traversal, absolute paths,
/// null bytes, and symlinks.
///
/// This reuses the same security principles as `sanitizer.rs` and the
/// zip extraction in `updater.rs`.
fn is_safe_archive_path(path: &str) -> bool {
    // Reject empty paths — an empty path resolves to the staging
    // directory itself, which would cause unexpected behavior.
    if path.is_empty() {
        return false;
    }

    // Reject null bytes
    if path.contains('\0') {
        return false;
    }

    // Reject absolute paths (Unix and Windows)
    if path.starts_with('/') || path.starts_with('\\') {
        return false;
    }

    // Reject Windows drive letters (e.g., C:\, D:\)
    if path.len() >= 2 {
        let bytes = path.as_bytes();
        if let (Some(&b1), Some(&b0)) = (bytes.get(1), bytes.first()) {
            if b1 == b':' && b0.is_ascii_alphabetic() {
                return false;
            }
        }
    }

    // Reject backslashes and colons to prevent NTFS ADS
    // (Alternate Data Stream) exploits and platform-specific directory
    // traversal bypasses. Standard ZIP archives must only use forward
    // slashes (/) as directory separators.
    if path.contains('\\') || path.contains(':') {
        return false;
    }

    // Component-based validation: reject ".", "..", and empty components
    // (e.g., double slashes "profiles//my-sub.yaml" or "profiles/./my-sub.yaml").
    // This is more robust than substring matching and catches all traversal vectors.
    for component in path.split('/') {
        if component.is_empty() || component == "." || component == ".." {
            return false;
        }
    }

    true
}

/// Atomically move a file, falling back to copy + delete if `fs::rename`
/// fails with `EXDEV` (cross-device link).
///
/// This is necessary because `staging_dir` (inside `app_data_dir`) and
/// destination directories (`profiles_dir`, `core_dir`) may reside on
/// different filesystems or mount points.
fn atomic_rename(src: &Path, dst: &Path) -> Result<(), String> {
    match fs::rename(src, dst) {
        Ok(()) => Ok(()),
        Err(rename_err) => {
            // `fs::rename` failed (e.g., EXDEV — cross-device link).
            // Fall back to copy + rename via a temporary file in the
            // destination directory so the destination is never left in
            // a partially-written state.
            let dst_dir = dst
                .parent()
                .ok_or_else(|| format!("No parent dir for {dst:?}"))?;
            // Use UUID for uniqueness — SystemTime nanos can collide on
            // platforms with low clock resolution (e.g., Windows ~15 ms).
            let temp_path = dst_dir.join(format!(".tmp-atomic-{}", uuid::Uuid::new_v4()));

            if let Err(e) = fs::copy(src, &temp_path) {
                if fs::remove_file(&temp_path).is_err() {
                    eprintln!("[Backup] Failed to clean up temporary file");
                }
                return Err(format!(
                    "Failed to move {src:?} to {dst:?}: \
                     rename failed ({rename_err}), copy fallback failed ({e})"
                ));
            }
            if let Err(e) = fs::rename(&temp_path, dst) {
                if fs::remove_file(&temp_path).is_err() {
                    eprintln!("[Backup] Failed to clean up temporary file");
                }
                return Err(format!(
                    "Failed to move {src:?} to {dst:?}: \
                     rename failed ({rename_err}), temp rename failed ({e})"
                ));
            }
            let _ = fs::remove_file(src);
            Ok(())
        }
    }
}

/// Verify a file's SHA-256 against the manifest.
fn verify_sha256(path: &Path, expected: &str) -> Result<(), String> {
    let actual = sha256_file(path)?;
    if actual.to_lowercase() != expected.to_lowercase() {
        return Err(format!(
            "Checksum mismatch for {path:?}: expected {expected}, got {actual}"
        ));
    }
    Ok(())
}

/// Import a backup ZIP file with transactional restore.
///
/// Flow:
/// 1. Open ZIP, read manifest, validate version
/// 2. Check each entry for path traversal / zip bomb
/// 3. Extract to staging directory
/// 4. Verify all checksums
/// 5. Back up current files → swap staged files in → clean up
/// 6. On any failure: delete staging, restore backup
#[tauri::command]
pub async fn import_backup(app: AppHandle) -> Result<String, String> {
    let paths = ensure_app_storage(&app)?;

    // Prompt user for file to import
    let (tx, rx) = tokio::sync::oneshot::channel();
    app.dialog()
        .file()
        .add_filter("ZIP", &["zip"])
        .pick_file(move |path| {
            let _ = tx.send(path);
        });
    let file_path = rx
        .await
        .map_err(|_rx| "Dialog cancelled".to_owned())?
        .ok_or_else(|| "Import cancelled".to_owned())?;

    let open_path = file_path
        .as_path()
        .ok_or_else(|| "Invalid file path".to_owned())?
        .to_path_buf();

    // Phase 1-4: Validate and stage (on blocking thread)
    let paths_clone = paths.clone();
    let staging_result =
        tokio::task::spawn_blocking(move || -> Result<(BackupManifest, PathBuf, Option<crate::Settings>), String> {
            // Open the archive
            let file = fs::File::open(&open_path)
                .map_err(|e| format!("Failed to open backup file: {e}"))?;
            let mut archive = zip::ZipArchive::new(file)
                .map_err(|e| format!("Failed to read ZIP archive: {e}"))?;

            // Read manifest first — use by_name for O(1) lookup
            let mut manifest_str = String::new();
            archive
                .by_name("manifest.json")
                .map_err(|_zip| "Backup archive is missing manifest.json".to_owned())?
                .take(10 * 1024 * 1024)
                .read_to_string(&mut manifest_str)
                .map_err(|e| format!("Failed to read manifest: {e}"))?;

            let manifest: BackupManifest = serde_json::from_str(&manifest_str)
                .map_err(|e| format!("Failed to parse manifest: {e}"))?;

            if manifest.version > MANIFEST_VERSION {
                return Err(format!(
                    "Backup manifest version {} is newer than supported version {}. \
                     Please update Zephyr.",
                    manifest.version, MANIFEST_VERSION
                ));
            }

            // Create staging directory — use UUID for uniqueness since
            // SystemTime millisecond timestamps can collide on platforms
            // with low clock resolution (e.g., Windows ~15 ms).
            let staging_dir = paths_clone
                .app_data_dir
                .join(format!(".backup-staging-{}", uuid::Uuid::new_v4()));
            fs::create_dir_all(&staging_dir)
                .map_err(|e| format!("Failed to create staging directory: {e}"))?;

            // Extract and validate each file inside a closure so that any
            // error triggers a single, centralized cleanup of the staging dir.
            let mut total_uncompressed: u64 = 0;
            let mut extract_all = || -> Result<Option<crate::Settings>, String> {
                let mut staged_settings: Option<crate::Settings> = None;
                for entry in &manifest.files {
                    if !is_safe_archive_path(&entry.path) {
                        return Err(format!("Unsafe path in backup archive: {}", entry.path));
                    }

                    if entry.path.starts_with("profiles/") {
                        let file_name = entry.path.strip_prefix("profiles/").unwrap_or(&entry.path);
                        zephyr_core::config::sanitizer::sanitize_config_file_name(
                            file_name.to_owned(),
                        )
                        .map_err(|e| format!("Invalid profile filename in backup: {e}"))?;
                    }

                    // Find the entry in the ZIP by name — use by_name for O(1) lookup
                    let zip_entry = archive.by_name(&entry.path).map_err(|_zip| {
                        format!(
                            "File '{}' listed in manifest not found in archive",
                            entry.path
                        )
                    })?;

                    // Reject symlinks
                    if zip_entry.is_symlink() {
                        return Err(format!("Refusing to extract symlink: {}", entry.path));
                    }

                    // Zip bomb: check uncompressed size
                    let uncompressed = zip_entry.size();
                    total_uncompressed = total_uncompressed.saturating_add(uncompressed);
                    if total_uncompressed > MAX_BACKUP_SIZE {
                        return Err("Backup archive exceeds 200 MB uncompressed limit".to_owned());
                    }

                    // Zip bomb: check compression ratio only for files larger than
                    // 1 MB to avoid false positives on small, highly-compressible
                    // config files (e.g., YAML profiles with many comments).
                    let compressed = zip_entry.compressed_size();
                    if uncompressed > 1024 * 1024
                        && compressed > 0
                        && uncompressed > compressed.saturating_mul(MAX_COMPRESSION_RATIO)
                    {
                        return Err(
                            "Suspicious compression ratio detected (possible zip bomb)".to_owned()
                        );
                    }

                    // Verify size matches manifest
                    if uncompressed != entry.size {
                        return Err(format!(
                            "Size mismatch for {}: manifest says {} bytes, \
                             archive has {} bytes",
                            entry.path, entry.size, uncompressed
                        ));
                    }

                    // Create parent directories if needed (e.g., profiles/)
                    let dest_path = staging_dir.join(&entry.path);
                    if let Some(parent) = dest_path.parent() {
                        fs::create_dir_all(parent)
                            .map_err(|e| format!("Failed to create directory: {e}"))?;
                    }

                    // Extract file — limit bytes written to the declared
                    // uncompressed size to prevent zip-bomb bypass via
                    // spoofed size headers.
                    let mut out_file = fs::File::create(&dest_path)
                        .map_err(|e| format!("Failed to create {dest_path:?}: {e}"))?;
                    let mut limited_reader = zip_entry.take(uncompressed);
                    std::io::copy(&mut limited_reader, &mut out_file)
                        .map_err(|e| format!("Failed to extract {}: {e}", entry.path))?;
                    drop(out_file);

                    // Verify checksum
                    verify_sha256(&dest_path, &entry.sha256)?;

                    // Sanitize YAML content for profile YAMLs and run_config.yaml.
                    // Fail closed: any failure here aborts the import instead of
                    // committing the original, unsanitized file. Only mapping
                    // or sequence documents can carry dangerous keys; an encrypted profile
                    // arrives as a single base64 scalar and must be left
                    // byte-for-byte untouched, since re-serializing it would
                    // append a newline and break the strict base64 decoder.
                    if entry.path.starts_with("profiles/") || entry.path == "run_config.yaml" {
                        let content = fs::read_to_string(&dest_path)
                            .map_err(|e| format!("Failed to read extracted {}: {e}", entry.path))?;
                        let mut yaml_value = serde_yaml::from_str::<serde_yaml::Value>(&content)
                            .map_err(|e| {
                                format!("Invalid YAML in backup file {}: {e}", entry.path)
                            })?;
                        // A tagged root (e.g. `!profile` on a mapping) parses
                        // as a Tagged value, not a Mapping: sanitize the
                        // tagged document itself, not just untagged roots.
                        // A clean mapping is left untouched: re-serializing it
                        // would discard comments (including subscription URLs
                        // stored as comments) even when nothing was removed.
                        let target = unwrap_tagged(&mut yaml_value);
                        // The sanitizer also handles sequences recursively,
                        // so a sequence-rooted document gets the same
                        // treatment; only scalars (e.g. encrypted profiles,
                        // which arrive as a single base64 string) are skipped.
                        if matches!(
                            target,
                            serde_yaml::Value::Mapping(_) | serde_yaml::Value::Sequence(_)
                        ) {
                            let before = target.clone();
                            zephyr_core::config::sanitizer::remove_dangerous_keys_internal_pub(
                                target, false,
                            );
                            if *target != before {
                                let mut sanitized_content = serde_yaml::to_string(&yaml_value)
                                    .map_err(|e| {
                                        format!("Failed to serialize sanitized {}: {e}", entry.path)
                                    })?;
                                // Re-serialization drops every comment, but
                                // the subscription URL / info lines are
                                // functional metadata for legacy profiles
                                // (the app reads them back as `# URL: ` /
                                // `# SUB_INFO: `). Keep those lines when the
                                // sanitizer had to rewrite the file.
                                sanitized_content =
                                    preserve_subscription_comments(&content, sanitized_content);
                                fs::write(&dest_path, sanitized_content).map_err(|e| {
                                    format!("Failed to write sanitized {}: {e}", entry.path)
                                })?;
                            }
                        }
                    }

                    // Validate settings.json before commit so a corrupt
                    // archive doesn't overwrite the user's working
                    // settings file. Convert to `Settings` here, in the
                    // staging phase: the migration chain runs on the
                    // converted value (see `migrate_settings`), so a
                    // type mismatch fails the import either way — doing
                    // it here fails before any file is replaced, and the
                    // file is parsed once instead of twice.
                    if entry.path == "settings.json" {
                        let content = fs::read_to_string(&dest_path)
                            .map_err(|e| format!("Failed to read extracted settings.json: {e}"))?;
                        // Validate that settings.json is syntactically valid JSON.
                        // We use serde_json::Value (not Settings) here because
                        // older backups may have a different schema version that
                        // wouldn't deserialize into Settings directly. The
                        // migration chain handles schema upgrades during reload.
                        let mut value = serde_json::from_str::<serde_json::Value>(&content)
                            .map_err(|e| {
                                format!("Extracted settings.json is not valid JSON: {e}")
                            })?;
                        // A stored User-Agent the backend would reject (too
                        // long, control characters) is dropped here instead
                        // of committed: the HTTP client builder replaces it
                        // with the default on every download, every sync
                        // rejects it, and later settings writes would just
                        // re-serialize it. The rest of the backup restores
                        // as-is; the user re-enters the UA if they want one.
                        if strip_invalid_subscription_user_agent(&mut value) {
                            let cleaned = serde_json::to_string_pretty(&value).map_err(|e| {
                                format!("Failed to serialize cleaned settings.json: {e}")
                            })?;
                            fs::write(&dest_path, cleaned).map_err(|e| {
                                format!("Failed to write cleaned settings.json: {e}")
                            })?;
                        }
                        // Capture the staged settings after the strip above,
                        // so they match what was actually written: the import
                        // handler reads them to restore the disabled
                        // subscription user-agent triple when the backup
                        // carries one.
                        staged_settings = Some(
                            serde_json::from_value::<crate::Settings>(value).map_err(|e| {
                                format!(
                                    "Staged settings.json is incompatible with the current Settings schema: {e}"
                                )
                            })?,
                        );
                    }
                }
                Ok(staged_settings)
            };

            let staged_settings = match extract_all() {
                Ok(settings) => settings,
                Err(e) => {
                    let _ = fs::remove_dir_all(&staging_dir);
                    return Err(e);
                }
            };

            Ok((manifest, staging_dir, staged_settings))
        })
        .await
        .map_err(|e| format!("Import task failed: {e}"))?;

    // Phase 5: Commit — atomically swap files into place.
    // All blocking I/O (create_dir_all, atomic_rename, restore_rollback,
    // remove_dir_all) runs inside spawn_blocking to avoid blocking the
    // Tokio async executor.
    let (manifest, staging_dir, validated_settings) = match staging_result {
        Ok(res) => res,
        Err(e) => return Err(e),
    };

    let file_count = manifest.files.len();
    let app_version = manifest.app_version.clone();
    // Only the profiles this import delivered are sanitized: when the
    // reconciliation decrypts them (encryption off), and when it
    // encrypts (encryption on, via `sanitize_imported_encrypted_profiles`
    // — decrypt, strip, re-encrypt). Pre-existing encrypted profiles
    // are the user's own configuration, encrypted from disk as-is —
    // sanitizing them would strip keys the user configured and discard
    // ordinary comments. Built from the same destination map the
    // commit uses, so these are exactly the files the import placed.
    // (Built here because the commit closure below moves `manifest`.)
    let imported_profiles: std::collections::HashSet<PathBuf> = build_dest_map(&paths, &manifest)
        .into_iter()
        .filter(|(rel, _)| rel.starts_with("profiles/"))
        .map(|(_, dest)| dest)
        .collect();
    // The staged settings were already converted to `Settings` during
    // staging (see above), before any file was replaced: a field type
    // incompatible with `Settings` fails the import before the commit
    // instead of after it, and the file is parsed once. The validated
    // value is reused for the reload below.
    // Refuse to enable encryption when the machine key is session-only:
    // `patch_settings` refuses the same toggle for the same reason (a
    // session key is gone at the next start, so encrypting with it
    // would make every plaintext profile unrecoverable), and the
    // post-commit reconciliation can only warn and skip — the import
    // would otherwise report success while the setting claims
    // encryption is on and the profiles stay plaintext. The check
    // looks only at the imported value and the key: whether
    // encryption was already on before the import does not change
    // anything — with no persisted key the imported on-state cannot
    // be honored either way, so an already-on setting must not let
    // the import slip past.
    if let Some(settings) = &validated_settings {
        if settings.encrypt_configs
            && !crate::core_manager::core::crypto::is_machine_key_persisted()
        {
            let _ = tokio::fs::remove_dir_all(&staging_dir).await;
            return Err("Cannot enable config encryption: machine key is not persisted. Encrypted data would be lost on restart."
                .to_owned());
        }
    }
    let paths_clone = paths.clone();
    // Whether the backup carries settings: the post-commit
    // reconciliation below runs inside the commit task, after
    // `validated_settings` is moved into it, so the flag is captured
    // here.
    let import_carries_settings = validated_settings.is_some();
    // The AppHandle for the reconciliation below, which reads the
    // authoritative encryption setting from the in-memory state.
    let reconcile_app = app.clone();
    // The settings lock for the commit closure below; absent when the
    // state was never registered (then there is nothing to serialize).
    let commit_settings_arc = app
        .try_state::<SettingsState>()
        .map(|state| std::sync::Arc::clone(&state.0));

    let commit_result = tokio::task::spawn_blocking(move || -> Result<Option<String>, String> {
        // Hold the profile-transform guard across the whole commit: a
        // concurrent profile delete verifies the removal and retries
        // under this guard, so publishing a restored profile mid-delete
        // would let the retry delete the file the restore just reported
        // as restored. The commit itself is only renames (the
        // extraction already ran), so holding the guard here is cheap.
        let _transform_guard = crate::lock_profile_transform();
        // Serialize settings saves with the import: a save that lands
        // after the settings.json backup but before the staged install
        // would be overwritten by the import. Settings saves take the
        // settings lock, so holding it across the commit (after the
        // transform guard, matching every other writer) keeps them out
        // until the new file is in place. The guard is held through
        // the settings reload below, so no save can land between the
        // file swap and the in-memory publish either.
        let mut settings_guard = commit_settings_arc
            .as_ref()
            .map(|arc| arc.lock().unwrap_or_else(std::sync::PoisonError::into_inner));
        // Host policy stays local, including a strict requirement that this
        // platform cannot enforce. Never infer permission from the archive.
        let mut validated_settings = validated_settings;
        if let Some(imported) = &mut validated_settings {
            if settings_guard.as_deref().is_none_or(|local| {
                keep_local_kernel_policy(&staging_dir, imported, local).is_err()
            }) {
                let _ = fs::remove_dir_all(&staging_dir);
                return Err("Failed to preserve local kernel authorization".to_owned());
            }
        }
        // Hold the metadata lock across the commit too: the import
        // installs a new metadata.json, and a metadata writer (the
        // listing cleanup, a subscription save) that lands mid-commit
        // would read the old file and save it back over the imported
        // one. Taken after the settings guard, matching the global
        // transform → settings → metadata order.
        let _metadata_guard = crate::core_manager::core::crypto::lock_metadata();

        // Back up current files, then swap — use UUID for the rollback
        // directory name to avoid collisions and improve predictability.
        let backup_dir = paths_clone
            .app_data_dir
            .join(format!(".backup-rollback-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&backup_dir).map_err(|e| {
            // Clean up staging dir if rollback dir creation fails to
            // prevent leaked files on disk.
            let _ = fs::remove_dir_all(&staging_dir);
            format!("Failed to create rollback directory: {e}")
        })?;

        // Map relative paths to absolute destinations
        let dest_map = build_dest_map(&paths_clone, &manifest);

        // Two archive entries can sanitize to the same destination (e.g.
        // "profiles/foo.yaml" and "profiles/%66oo.yaml"): reject the import
        // rather than letting the second silently overwrite the first.
        {
            // On Windows/macOS filesystems "Work.yaml" and "work.yaml" are
            // the same file, so compare case-insensitively there; on Linux
            // they are distinct files and must both restore.
            let mut seen = std::collections::HashSet::new();
            for (_, dest_abs) in &dest_map {
                let raw_key = dest_abs.as_os_str().to_string_lossy();
                let key = if cfg!(windows) || cfg!(target_os = "macos") {
                    raw_key.to_lowercase()
                } else {
                    raw_key.into_owned()
                };
                if !seen.insert(key) {
                    let _ = fs::remove_dir_all(&staging_dir);
                    let _ = fs::remove_dir_all(&backup_dir);
                    return Err(format!(
                        "Duplicate destination in backup archive: {}",
                        dest_abs.display()
                    ));
                }
            }
        }

        // Commit phase: back up current files, then swap staged files in.
        // Wrapped in a closure so that any error triggers rollback + cleanup
        // in a single, centralized location.
        let mut newly_created: Vec<PathBuf> = Vec::new();

        let mut commit_result = || -> Result<(), String> {
            // Back up current files that will be replaced
            for (rel_path, dest_abs) in &dest_map {
                if dest_abs.exists() {
                    let backup_path = backup_path_for(&backup_dir, rel_path, dest_abs);
                    if let Some(parent) = backup_path.parent() {
                        fs::create_dir_all(parent)
                            .map_err(|e| format!("Failed to create backup dir: {e}"))?;
                    }
                    atomic_rename(dest_abs, &backup_path)?;
                }
            }

            // Move staged files into place.
            // Push to newly_created *before* attempting atomic_rename so that
            // a partial copy fallback failure is also cleaned up.
            for (rel_path, dest_abs) in &dest_map {
                let staged_path = staging_dir.join(rel_path);
                if !staged_path.exists() {
                    return Err(format!("Staged file {rel_path} missing before commit"));
                }
                if let Some(parent) = dest_abs.parent() {
                    fs::create_dir_all(parent)
                        .map_err(|e| format!("Failed to create dest dir: {e}"))?;
                }

                let is_new = !backup_path_for(&backup_dir, rel_path, dest_abs).exists();
                if is_new {
                    newly_created.push(dest_abs.clone());
                }

                atomic_rename(&staged_path, dest_abs)
                    .map_err(|e| format!("Failed to apply {rel_path}: {e}"))?;
            }
            Ok(())
        };

        // Clear Prism combined-rebuild confirmation BOTH before and after
        // committing files so neither a concurrent `start_core` during the swap
        // nor a partial commit / failed rollback can ever reuse stale confirmation.
        crate::prism::host::clear_combined_rebuild_confirmed();
        let commit_status = commit_result();
        crate::prism::host::clear_combined_rebuild_confirmed();

        if let Err(e) = commit_status {
            // Rollback: delete newly created files, then restore backups
            for created in &newly_created {
                let _ = fs::remove_file(created);
            }
            let _ = fs::remove_dir_all(&staging_dir);
            match restore_rollback(&backup_dir, &paths_clone) {
                Ok(()) => {
                    // Rollback succeeded — safe to delete backup dir
                    let _ = fs::remove_dir_all(&backup_dir);
                }
                Err(rollback_err) => {
                    // Rollback partially failed — preserve backup_dir
                    // so the user can manually recover their files.
                    eprintln!(
                        "[Backup] Restore and rollback failed. Original files retained."
                    );
                    return Err(format!(
                        "{e}. Rollback also failed: {rollback_err}. Original files preserved in {backup_dir:?}"
                    ));
                }
            }
            return Err(format!("{e}. Rolled back to previous state."));
        }

        // Success — clean up
        let _ = fs::remove_dir_all(&staging_dir);
        let _ = fs::remove_dir_all(&backup_dir);

        // Publish the validated settings (see the pre-commit
        // validation above) while still holding the settings lock:
        // a save landing between the commit and the reload would
        // overwrite the imported file with stale in-memory values,
        // and the reload would then publish those stale values as
        // the import's result. The staged file was already converted
        // to `Settings` before any file was replaced, so this step
        // cannot fail on an incompatible schema; `migrate_settings`
        // runs the schema migration and writes the result back to
        // the installed file, as before.
        if let Some(new_settings) = validated_settings {
            if let Some(guard) = settings_guard.as_deref_mut() {
                let settings_file = paths_clone.app_data_dir.join("settings.json");
                *guard = crate::migrate_settings(new_settings, &settings_file);
            }
        }
        // Release the settings lock explicitly: its last use is the
        // reload assignment above, and holding it to the end of the
        // closure would trip clippy's significant-drop-tightening lint.
        drop(settings_guard);

        // Reconcile the surviving profiles with the imported
        // `encrypt_configs` setting: profiles omitted from the archive
        // keep their old encryption state, so an import that enables
        // encryption would otherwise report it as on while plaintext
        // profiles remain (and vice versa). Both batches skip files
        // already in the target state, so this is a no-op once they
        // agree. Runs here, after the commit (the files are in place)
        // and after the reload above (the authoritative value is the
        // imported one), and the import only reports success once it
        // completes. A failure only warns: the files were already
        // committed, and the startup batch finishes the job on the
        // next start. Runs whether or not the backup carries settings:
        // a profile-only import leaves the current setting in force,
        // and the restored plaintext profiles would otherwise stay
        // plaintext while the app reports encryption as on.
        //
        // This runs inside the commit task, still holding the
        // profile-transform guard from the top of this closure — no
        // second acquisition here, the guard is not reentrant. That
        // is the point: a concurrent `patch_settings` toggle cannot
        // slip in between the commit and the sanitize/decrypt below
        // and decrypt the just-imported encrypted profiles without
        // sanitization (its transform takes the same guard).
        let reconcile_warning: Option<String> = {
            // Read under the transform lock, as `patch_settings` and
            // the startup batch do, so a concurrent toggle cannot be
            // undone by a stale value.
            let encrypt =
                crate::core_manager::core::crypto::authoritative_encrypt_configs(&reconcile_app);
            // Same rule as `patch_settings`: a session-only key is
            // gone at the next start, so encrypting with it would make
            // every plaintext profile unrecoverable. Decrypting
            // carries no such risk.
            if encrypt && !crate::core_manager::core::crypto::is_machine_key_persisted() {
                crate::emit_warn!(
                    Config,
                    CONFIG_ENCRYPT_FAILED,
                    "Skipped profile encryption after import: the machine key is not persisted"
                );
                // Say so in the result, not only in the event log: the
                // message below only appends a warning when this block
                // returns one, and returning None here would report a
                // plain success while the restored profiles stay plaintext
                // under an encryption-on setting.
                Some(
                    "Skipped profile encryption after import: the machine key is not persisted"
                        .to_owned(),
                )
            } else if !encrypt
                && !import_carries_settings
                && !settings_encrypt_authoritative(&paths_clone.app_data_dir, encrypt)
            {
                // The in-memory `encrypt_configs` value is only
                // trustworthy when settings.json on disk agrees with
                // it: after a startup that could not read
                // settings.json, the in-memory value is the `false`
                // default while the file may still say `true`, and
                // decrypting every profile on that default would undo
                // the user's encryption. The startup batch refuses
                // the same transform for the same reason. A
                // profile-only import carries no settings, so it
                // cannot repair the disagreement — skip the decrypt
                // branch and let the next start (once settings load)
                // finish the job.
                crate::emit_warn!(
                    Config,
                    CONFIG_DECRYPT_FAILED,
                    "Skipped profile decryption after import: settings.json could not be read, so the encryption setting is not authoritative"
                );
                Some(
                    "Skipped profile decryption after import: settings.json could not be read, so the encryption setting is not authoritative"
                        .to_owned(),
                )
            } else {
                // Warnings collected along the way: the encrypt branch below
                // may add a sanitize failure, and the batch error below may
                // add its own — all of them reach the result message.
                let mut warning: Option<String> = None;
                let result = if encrypt {
                    // The staging sanitizer cannot see through an encrypted
                    // profile, and this branch never decrypts: sanitize the
                    // imported encrypted profiles (decrypt, strip, re-encrypt)
                    // before encrypting the rest, or they would sit on disk
                    // unsanitized until encryption is turned off — and then
                    // decrypt onto disk as-is. A profile that cannot be
                    // sanitized must not stay in the profiles dir: move it to
                    // quarantine, where nothing loads it from, and say so —
                    // warning and continuing would leave its dangerous content
                    // live at runtime.
                    let failed =
                        crate::core_manager::core::crypto::sanitize_imported_encrypted_profiles(
                            &imported_profiles,
                        );
                    // A refused profile that can neither be quarantined
                    // nor removed stays in the profiles dir no matter what —
                    // and the commit already happened, so failing here would
                    // skip the encryption below and report a committed import
                    // as failed. Fold it into the warning and keep
                    // reconciling: the profiles still get encrypted, and the
                    // message says the quarantine failed.
                    match quarantine_unsanitized(&paths_clone.app_data_dir, &failed) {
                        Ok(Some(w)) => warning = Some(w),
                        Ok(None) => {}
                        Err(e) => {
                            warning = Some(match warning {
                                Some(w) => format!("{w}; {e}"),
                                None => e,
                            });
                        }
                    }
                    crate::core_manager::core::crypto::encrypt_all_profiles(
                        &paths_clone.profiles_dir,
                    )
                } else {
                    // Only profiles this import delivered are sanitized on
                    // decrypt (see `imported_profiles` above); pre-existing
                    // encrypted profiles decrypt as-is.
                    let (decrypt_result, refused) =
                        crate::core_manager::core::crypto::decrypt_all_profiles(
                            &paths_clone.profiles_dir,
                            Some(&imported_profiles),
                        );
                    // A profile the sanitizer refused stays encrypted on
                    // disk, and would decrypt onto disk as-is the next time
                    // encryption is turned off: quarantine it the same way
                    // the encrypt branch quarantines profiles it could not
                    // sanitize, instead of warning and continuing.
                    // Same as the encrypt branch above: the commit already
                    // happened, so a quarantine failure is a warning, not a
                    // failed import — and it must not skip the decrypt result
                    // below either.
                    match quarantine_unsanitized(&paths_clone.app_data_dir, &refused) {
                        Ok(Some(w)) => warning = Some(w),
                        Ok(None) => {}
                        Err(e) => {
                            warning = Some(match warning {
                                Some(w) => format!("{w}; {e}"),
                                None => e,
                            });
                        }
                    }
                    decrypt_result
                };
                if let Err(e) = result {
                    if encrypt {
                        crate::emit_warn!(
                            Config,
                            CONFIG_ENCRYPT_FAILED,
                            "Failed to encrypt some profiles after import: {e}"
                        );
                    } else {
                        crate::emit_warn!(
                            Config,
                            CONFIG_DECRYPT_FAILED,
                            "Failed to decrypt some profiles after import: {e}"
                        );
                    }
                    Some(match warning {
                        Some(w) => format!("{w}; {e}"),
                        None => e,
                    })
                } else {
                    warning
                }
            }
        };
        // Clear again after the profile encrypt/decrypt pass completes so any
        // concurrent rebuild that started mid-import cannot confirm stale bytes.
        crate::prism::host::clear_combined_rebuild_confirmed();
        Ok(reconcile_warning)
    })
    .await
    .map_err(|e| format!("Commit task failed: {e}"))?;

    let reconcile_warning = commit_result?;

    // The files are restored either way, and the startup batch finishes
    // the job on the next start — so this stays a success. But say so
    // in the message, not only in the event log: otherwise the settings
    // claim encryption is on while some profiles are still plaintext.
    Ok(match reconcile_warning {
        Some(warning) => format!(
            "Backup restored successfully ({file_count} files from v{app_version}) — warning: {warning}"
        ),
        None => format!(
            "Backup restored successfully ({file_count} files from v{app_version})"
        ),
    })
}

fn keep_local_kernel_policy(
    staging: &std::path::Path,
    imported: &mut crate::Settings,
    local: &crate::Settings,
) -> std::io::Result<()> {
    if imported.node_federation != local.node_federation
        || imported.protect_during_disconnect != local.protect_during_disconnect
    {
        imported.node_federation = local.node_federation;
        imported.protect_during_disconnect = local.protect_during_disconnect;
        fs::write(
            staging.join("settings.json"),
            serde_json::to_vec_pretty(imported)?,
        )?;
    }
    Ok(())
}

/// Drop an invalid `subscription_user_agent` from imported settings.
/// The backend rejects it on every sync (`validate_user_agent`: over 512
/// bytes, or control characters) and the HTTP client builder replaces it
/// with the default on every download, so keeping it would only leave a
/// stale value that later settings writes re-serialize. An absent, empty,
/// or valid value is untouched; a non-string value is left for the Settings
/// conversion (null deserializes as absent; other types are rejected).
/// Returns true when the settings object changed: the field was removed, or a valid value was rewritten in trimmed form.
fn strip_invalid_subscription_user_agent(settings: &mut serde_json::Value) -> bool {
    let Some(obj) = settings.as_object_mut() else {
        return false;
    };
    let Some(ua) = obj.get("subscription_user_agent") else {
        return false;
    };
    let Some(text) = ua.as_str() else {
        return false;
    };
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return false;
    }
    if zephyr_core::config::subscription::validate_user_agent(trimmed).is_ok() {
        // Valid, but store the trimmed value: the check above validates
        // the trimmed string, so keeping the untrimmed one would leave a
        // value the validator itself rejects (a short UA padded with
        // spaces past 512 bytes) in settings.json.
        if trimmed != text {
            obj.insert(
                "subscription_user_agent".to_owned(),
                serde_json::Value::String(trimmed.to_owned()),
            );
            return true;
        }
        return false;
    }
    obj.remove("subscription_user_agent");
    true
}

/// Subscription metadata lives in `# URL: ` / `# SUB_INFO: ` comment lines
/// that YAML re-serialization would discard. When a file had to be
/// rewritten, carry those lines over to the new text (in original order,
/// ahead of the document); other comments are not functional metadata and
/// are not preserved.
pub(crate) fn preserve_subscription_comments(original: &str, serialized: String) -> String {
    let kept: Vec<&str> = original
        .lines()
        .filter(|line| line.starts_with("# URL: ") || line.starts_with("# SUB_INFO: "))
        .collect();
    if kept.is_empty() {
        return serialized;
    }
    let mut out = String::new();
    for line in kept {
        out.push_str(line);
        out.push('\n');
    }
    out.push_str(&serialized);
    out
}

/// Unwrap YAML tag layers to reach the document itself: a root like
/// `!profile` on a mapping parses as `Value::Tagged`, not `Value::Mapping`.
fn unwrap_tagged(value: &mut serde_yaml::Value) -> &mut serde_yaml::Value {
    let mut current = value;
    while let serde_yaml::Value::Tagged(tagged) = current {
        current = &mut tagged.value;
    }
    current
}

/// Path under `backup_dir` where the pre-existing file at `dest_abs` is
/// stored during commit. For profiles this must be the sanitized
/// destination name, not the raw archive name: rollback walks the backup
/// directory and maps names back to destinations, so storing a raw name
/// like "profiles/foo.yaml." would restore the original to the wrong file
/// and lose the file that was actually overwritten.
fn backup_path_for(backup_dir: &Path, rel_path: &str, dest_abs: &Path) -> PathBuf {
    if rel_path.starts_with("profiles/") {
        if let Some(name) = dest_abs.file_name() {
            return backup_dir.join("profiles").join(name);
        }
    }
    backup_dir.join(rel_path)
}

/// Map manifest relative paths to absolute destination paths.
fn build_dest_map(paths: &AppPaths, manifest: &BackupManifest) -> Vec<(String, PathBuf)> {
    manifest
        .files
        .iter()
        .filter_map(|entry| {
            let dest = if entry.path.starts_with("profiles/") {
                let file_name = entry.path.strip_prefix("profiles/").unwrap_or(&entry.path);
                let safe_name =
                    zephyr_core::config::sanitizer::sanitize_config_file_name(file_name.to_owned())
                        .ok()?;
                paths.profiles_dir.join(safe_name)
            } else if entry.path == "settings.json" {
                paths.app_data_dir.join("settings.json")
            } else if entry.path == "run_config.yaml" {
                paths.core_dir.join("run_config.yaml")
            } else if entry.path == "metadata.json" {
                paths.profiles_dir.join("metadata.json")
            } else {
                // Reject unknown paths to prevent crafted archives from
                // overwriting arbitrary application directories.
                return None;
            };
            Some((entry.path.clone(), dest))
        })
        .collect()
}

/// Restore all files from the rollback directory to their original locations.
///
/// Collects all file paths into a `Vec` *before* performing any renames.
/// Modifying a directory tree while iterating over it with `fs::read_dir`
/// is unsafe and platform-dependent — on Windows it can skip files,
/// return duplicates, or fail with an error.
///
/// Returns `Ok(())` if all files were restored successfully, or `Err` if
/// any file failed. The caller should preserve `backup_dir` on `Err` to
/// allow manual recovery.
fn restore_rollback(backup_dir: &Path, paths: &AppPaths) -> Result<(), String> {
    // Phase 1: Walk the backup dir and collect all (src, dest) pairs.
    let mut files_to_restore: Vec<(PathBuf, PathBuf)> = Vec::new();

    fn walk_dir(dir: &Path, base: &Path, paths: &AppPaths, files: &mut Vec<(PathBuf, PathBuf)>) {
        if let Ok(entries) = fs::read_dir(dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    walk_dir(&path, base, paths, files);
                } else if let Ok(rel) = path.strip_prefix(base) {
                    if let Some(dest) = map_rel_to_dest(rel, paths) {
                        files.push((path, dest));
                    } else {
                        eprintln!("[Backup] Unknown rollback entry");
                    }
                } else {
                    eprintln!("[Backup] Invalid rollback entry");
                }
            }
        }
    }

    walk_dir(backup_dir, backup_dir, paths, &mut files_to_restore);

    // Phase 2: Restore each file — safe because the directory iterator
    // has already been fully consumed.
    let mut errors = Vec::new();
    for (src, dest) in &files_to_restore {
        if let Some(parent) = dest.parent() {
            let _ = fs::create_dir_all(parent);
        }
        // Remove the partial replacement at dest before restoring the
        // original. On Windows, fs::rename does not overwrite an existing
        // file, so a partial commit would block the rollback.
        if dest.exists() {
            let _ = fs::remove_file(dest);
        }
        if let Err(e) = atomic_rename(src, dest) {
            let rel = src.strip_prefix(backup_dir).unwrap_or(src);
            eprintln!("[Backup] Could not restore an entry");
            errors.push(format!("{rel:?}: {e}"));
        }
    }

    if errors.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "Rollback failed for {} file(s): {}",
            errors.len(),
            errors.join(", ")
        ))
    }
}

/// Map a relative path (from backup dir) to its absolute destination.
///
/// Uses `Path` methods instead of string matching to be platform-agnostic
/// (Windows uses backslash separators).
fn map_rel_to_dest(rel: &Path, paths: &AppPaths) -> Option<PathBuf> {
    if rel.starts_with("profiles") {
        let file_name = rel.strip_prefix("profiles").unwrap_or(rel);
        Some(paths.profiles_dir.join(file_name))
    } else if rel == Path::new("settings.json") {
        Some(paths.app_data_dir.join("settings.json"))
    } else if rel == Path::new("run_config.yaml") {
        Some(paths.core_dir.join("run_config.yaml"))
    } else if rel == Path::new("metadata.json") {
        Some(paths.profiles_dir.join("metadata.json"))
    } else {
        None
    }
}

/// Pick a quarantine target that does not clobber an earlier copy:
/// `rename` overwrites on Unix, so a second failed profile with the
/// same file name would silently replace the first one. The first copy
/// keeps its name; later ones get ` (1)`, ` (2)`, … before the
/// extension.
fn quarantine_target(quarantine_dir: &Path, name: &std::ffi::OsStr) -> PathBuf {
    let target = quarantine_dir.join(name);
    if !target.exists() {
        return target;
    }
    let name_path = Path::new(name);
    let stem = name_path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| name.to_string_lossy().into_owned());
    let ext = name_path
        .extension()
        .map(|e| format!(".{}", e.to_string_lossy()))
        .unwrap_or_default();
    let mut n = 1;
    loop {
        let candidate = quarantine_dir.join(format!("{stem} ({n}){ext}"));
        if !candidate.exists() {
            return candidate;
        }
        n += 1;
    }
}

/// Whether the in-memory `encrypt_configs` value is confirmed by
/// settings.json on disk: the file must parse, and its
/// `encrypt_configs` must match the in-memory value. After a startup
/// that could not read settings.json, the in-memory value is the
/// `false` default while the file may still say `true` — decrypting
/// on that default would undo the user's encryption, so the value
/// counts as not authoritative. A missing or unparsable file says
/// nothing about the profiles on disk, matching the startup batch.
fn settings_encrypt_authoritative(app_data_dir: &Path, encrypt: bool) -> bool {
    let settings_file = app_data_dir.join("settings.json");
    match std::fs::read_to_string(&settings_file) {
        Ok(content) => serde_json::from_str::<crate::Settings>(&content)
            .is_ok_and(|on_disk| on_disk.encrypt_configs == encrypt),
        Err(_) => false,
    }
}

/// Move profiles the sanitizer refused into quarantine, where nothing
/// loads them from, and describe what happened for the result message.
/// Returns `None` when there is nothing to quarantine. A profile that
/// could not be moved is removed from the live profiles dir instead:
/// its original survives in the backup archive, and leaving it would
/// keep its dangerous content live at runtime. When even the removal
/// fails, the import fails: a refused profile must never be silently
/// left live behind a success message.
fn quarantine_unsanitized(
    app_data_dir: &Path,
    failed: &[PathBuf],
) -> Result<Option<String>, String> {
    if failed.is_empty() {
        return Ok(None);
    }
    let quarantine_dir = app_data_dir.join("quarantine");
    let mut quarantined = 0usize;
    let mut removed = 0usize;
    let mut left: Vec<PathBuf> = Vec::new();
    for path in failed {
        // `rename` overwrites on Unix: a second failed profile with the
        // same file name would silently replace the first copy. Pick a
        // free name first, so every failed profile is actually preserved.
        let moved = match path.file_name() {
            Some(name) => {
                std::fs::create_dir_all(&quarantine_dir).is_ok()
                    && std::fs::rename(path, quarantine_target(&quarantine_dir, name)).is_ok()
            }
            None => false,
        };
        if moved {
            quarantined += 1;
        } else if std::fs::remove_file(path).is_ok() {
            removed += 1;
        } else {
            left.push(path.clone());
        }
    }
    if !left.is_empty() {
        return Err(format!(
            "{} refused profile(s) could not be quarantined or removed and remain in the profiles directory: {}",
            left.len(),
            left.iter()
                .map(|p| p.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    Ok(Some(if removed == 0 {
        format!(
            "{} imported encrypted profile(s) could not be sanitized and were moved to quarantine",
            failed.len()
        )
    } else {
        format!(
            "{} imported encrypted profile(s) could not be sanitized ({} moved to quarantine, {} removed from the profiles directory)",
            failed.len(),
            quarantined,
            removed
        )
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backup_cannot_transfer_or_revoke_helper_authority() -> std::io::Result<()> {
        let folder = tempfile::tempdir()?;
        for grant in [None, Some(false), Some(true)] {
            let local = crate::Settings {
                node_federation: grant,
                ..Default::default()
            };
            let mut imported = crate::Settings {
                node_federation: Some(grant != Some(true)),
                ..Default::default()
            };
            keep_local_kernel_policy(folder.path(), &mut imported, &local)?;
            let stored: crate::Settings =
                serde_json::from_slice(&fs::read(folder.path().join("settings.json"))?)?;
            assert_eq!(stored.node_federation, grant);
            assert_eq!(imported.node_federation, grant);
        }
        Ok(())
    }

    #[test]
    fn backup_cannot_change_disconnect_protection_even_with_matching_grants() -> std::io::Result<()>
    {
        for strict in [None, Some(false), Some(true)] {
            let folder = tempfile::tempdir()?;
            let local = crate::Settings {
                protect_during_disconnect: strict,
                ..Default::default()
            };
            let mut imported = crate::Settings {
                protect_during_disconnect: Some(strict != Some(true)),
                ..Default::default()
            };
            keep_local_kernel_policy(folder.path(), &mut imported, &local)?;
            let stored: crate::Settings =
                serde_json::from_slice(&fs::read(folder.path().join("settings.json"))?)?;
            assert_eq!(stored.protect_during_disconnect, strict);
            assert_eq!(imported.protect_during_disconnect, strict);
        }
        Ok(())
    }

    #[test]
    fn test_strip_invalid_subscription_user_agent() {
        // A valid UA is kept.
        let mut value = serde_json::json!({"subscription_user_agent": "clash-verge/2.3.0"});
        assert!(!strip_invalid_subscription_user_agent(&mut value));
        assert_eq!(value["subscription_user_agent"], "clash-verge/2.3.0");

        // An oversized UA is dropped (same 512-byte cap as the backend).
        let mut value = serde_json::json!({"subscription_user_agent": "a".repeat(513)});
        assert!(strip_invalid_subscription_user_agent(&mut value));
        assert!(value.get("subscription_user_agent").is_none());

        // A UA with control characters is dropped.
        let mut value = serde_json::json!({"subscription_user_agent": "MyAgent/1.0\nBeta"});
        assert!(strip_invalid_subscription_user_agent(&mut value));
        assert!(value.get("subscription_user_agent").is_none());

        // A valid UA padded with spaces is kept trimmed, not dropped and
        // not left padded: the validator checks the trimmed value, so the
        // padded original is one it would itself reject.
        let mut value = serde_json::json!({"subscription_user_agent": "   clash-verge/2.3.0   "});
        assert!(strip_invalid_subscription_user_agent(&mut value));
        assert_eq!(value["subscription_user_agent"], "clash-verge/2.3.0");

        // An absent field is untouched.
        let mut value = serde_json::json!({"other": 1});
        assert!(!strip_invalid_subscription_user_agent(&mut value));

        // A non-string value is left for the Settings conversion to reject.
        let mut value = serde_json::json!({"subscription_user_agent": 42});
        assert!(!strip_invalid_subscription_user_agent(&mut value));
    }

    #[test]
    fn test_is_safe_archive_path() {
        assert!(is_safe_archive_path("settings.json"));
        assert!(is_safe_archive_path("profiles/my-sub.yaml"));
        assert!(!is_safe_archive_path("../settings.json"));
        assert!(!is_safe_archive_path("profiles/../settings.json"));
        assert!(!is_safe_archive_path("/etc/passwd"));
        assert!(!is_safe_archive_path("C:\\Windows\\system32"));
        assert!(!is_safe_archive_path("profiles\\sub.yaml"));
        assert!(!is_safe_archive_path("profiles/\0sub.yaml"));
    }

    #[test]
    fn test_quarantine_target_uniquifies() {
        // `rename` overwrites on Unix: without a free name, a second
        // failed profile with the same file name would silently
        // replace the first copy.
        let dir =
            std::env::temp_dir().join(format!("zephyr_test_quarantine_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let name = std::ffi::OsStr::new("profile.yaml");
        assert_eq!(quarantine_target(&dir, name), dir.join("profile.yaml"));
        std::fs::write(dir.join("profile.yaml"), b"").unwrap();
        assert_eq!(quarantine_target(&dir, name), dir.join("profile (1).yaml"));
        std::fs::write(dir.join("profile (1).yaml"), b"").unwrap();
        assert_eq!(quarantine_target(&dir, name), dir.join("profile (2).yaml"));
        // No extension: the counter goes at the end of the name.
        let plain = std::ffi::OsStr::new("README");
        std::fs::write(dir.join("README"), b"").unwrap();
        assert_eq!(quarantine_target(&dir, plain), dir.join("README (1)"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_settings_encrypt_authoritative() {
        let dir =
            std::env::temp_dir().join(format!("zephyr_test_settings_auth_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let write_settings = |encrypt: bool| {
            let mut value = serde_json::to_value(crate::Settings::default()).unwrap();
            value["encrypt_configs"] = serde_json::json!(encrypt);
            std::fs::write(
                dir.join("settings.json"),
                serde_json::to_string(&value).unwrap(),
            )
            .unwrap();
        };

        // Missing file: nothing on disk confirms the in-memory value.
        assert!(!settings_encrypt_authoritative(&dir, false));
        assert!(!settings_encrypt_authoritative(&dir, true));

        // File agrees with the in-memory value: authoritative.
        write_settings(true);
        assert!(settings_encrypt_authoritative(&dir, true));
        assert!(!settings_encrypt_authoritative(&dir, false));

        // File disagrees: the in-memory value is the
        // unreadable-settings default, not the user's setting.
        write_settings(false);
        assert!(settings_encrypt_authoritative(&dir, false));
        assert!(!settings_encrypt_authoritative(&dir, true));

        // Unparsable file: not authoritative either way.
        std::fs::write(dir.join("settings.json"), "{not json").unwrap();
        assert!(!settings_encrypt_authoritative(&dir, false));
        assert!(!settings_encrypt_authoritative(&dir, true));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_quarantine_unsanitized_moves_to_quarantine() {
        let dir = std::env::temp_dir().join(format!(
            "zephyr_test_quarantine_move_{}",
            std::process::id()
        ));
        let profiles = dir.join("profiles");
        std::fs::create_dir_all(&profiles).unwrap();
        let bad = profiles.join("bad.yaml");
        std::fs::write(&bad, b"danger").unwrap();

        let result = quarantine_unsanitized(&dir, std::slice::from_ref(&bad));
        assert!(result.is_ok());
        let warning = result.unwrap();
        assert!(warning.is_some());
        assert!(warning.unwrap().contains("moved to quarantine"));
        assert!(!bad.exists());
        assert!(dir.join("quarantine").join("bad.yaml").exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_quarantine_unsanitized_removes_when_move_fails() {
        // `app_data_dir` as a file: creating the quarantine dir under
        // it fails, so the move fails; the profile is removed instead
        // and the import can still succeed with a warning.
        let dir = std::env::temp_dir().join(format!(
            "zephyr_test_quarantine_remove_{}",
            std::process::id()
        ));
        let profiles = dir.join("profiles");
        std::fs::create_dir_all(&profiles).unwrap();
        let bad = profiles.join("bad.yaml");
        std::fs::write(&bad, b"danger").unwrap();
        let app_data_as_file = dir.join("app_data");
        std::fs::write(&app_data_as_file, b"not a dir").unwrap();

        let result = quarantine_unsanitized(&app_data_as_file, std::slice::from_ref(&bad));
        assert!(result.is_ok());
        let warning = result.unwrap().unwrap();
        assert!(warning.contains("removed from the profiles directory"));
        assert!(!bad.exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    #[cfg(unix)]
    fn test_quarantine_unsanitized_fails_when_remove_fails() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = std::env::temp_dir().join(format!(
            "zephyr_test_quarantine_fail_{}",
            std::process::id()
        ));
        let profiles = dir.join("profiles");
        std::fs::create_dir_all(&profiles).unwrap();
        let bad = profiles.join("bad.yaml");
        std::fs::write(&bad, b"danger").unwrap();
        // A read-only profiles dir blocks both the move (rename out
        // of it) and the removal: the refused profile cannot be taken
        // out of the live dir, so the helper reports the failure — the
        // caller folds it into a warning and keeps reconciling instead
        // of failing the already-committed import.
        std::fs::set_permissions(&profiles, std::fs::Permissions::from_mode(0o555)).unwrap();
        // Root ignores the read-only bits: if a probe write still
        // succeeds, permissions are not enforced here and the failure
        // cannot be observed — skip rather than assert a false negative.
        let probe = profiles.join(".probe");
        if std::fs::write(&probe, b"").is_ok() {
            let _ = std::fs::remove_file(&probe);
            std::fs::set_permissions(&profiles, std::fs::Permissions::from_mode(0o755)).unwrap();
            let _ = std::fs::remove_dir_all(&dir);
            return;
        }
        let result = quarantine_unsanitized(&dir, std::slice::from_ref(&bad));
        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .contains("remain in the profiles directory"));
        assert!(bad.exists());
        std::fs::set_permissions(&profiles, std::fs::Permissions::from_mode(0o755)).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_backup_profile_filename_validation() {
        let paths = AppPaths {
            app_data_dir: PathBuf::from("/app_data"),
            core_dir: PathBuf::from("/core"),
            profiles_dir: PathBuf::from("/profiles"),
        };

        // Valid profile name
        let manifest = BackupManifest {
            version: 1,
            app_version: "1.0.0".to_owned(),
            created_at: "".to_owned(),
            files: vec![ManifestEntry {
                path: "profiles/valid-sub.yaml".to_owned(),
                sha256: "abc".to_owned(),
                size: 10,
            }],
        };
        let dest_map = build_dest_map(&paths, &manifest);
        assert_eq!(dest_map.len(), 1);

        // Invalid profile name (e.g. non-yaml or reserved name)
        let manifest_invalid = BackupManifest {
            version: 1,
            app_version: "1.0.0".to_owned(),
            created_at: "".to_owned(),
            files: vec![ManifestEntry {
                path: "profiles/invalid_ext.txt".to_owned(),
                sha256: "abc".to_owned(),
                size: 10,
            }],
        };
        let dest_map_invalid = build_dest_map(&paths, &manifest_invalid);
        assert_eq!(dest_map_invalid.len(), 0);
    }
}
