use base64::{engine::general_purpose::STANDARD as base64_standard, Engine as _};
use rand::RngExt as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};

use tauri::Manager as _;

use super::secure_io::{write_file_secure, write_file_secure_atomic};
use super::{AppPaths, FetchAs};

#[derive(serde::Serialize, serde::Deserialize, Default)]
pub(super) struct ProfilesMetadata {
    pub configs: std::collections::HashMap<String, ConfigMetadata>,
}

#[derive(serde::Serialize, serde::Deserialize, Clone, Default)]
pub(super) struct ConfigMetadata {
    pub url: Option<String>,
    pub sub_info: Option<String>,
    #[serde(default)]
    pub last_updated: Option<u64>, // Unix timestamp (seconds) of last successful update
    #[serde(default)]
    pub auto_update_interval: Option<u64>, // Auto-update interval in seconds for this subscription (0 = disabled)
    /// Per-subscription User-Agent override. When set, used instead of the global
    /// `subscription_user_agent` for downloading/updating this subscription.
    #[serde(default)]
    pub user_agent: Option<String>,
    /// Per-subscription opt-in (#284): let this subscription's own host resolve
    /// to a private/LAN address (split-horizon DNS, a hosts entry, a router
    /// DDNS name). Only the subscription URL's host is exempted; redirects to
    /// any other host keep the full SSRF checks. Absent in older metadata, so
    /// it defaults to `false`. Always written (also when `false`): the
    /// subscription commit merges the typed record over the preserved raw one,
    /// and an omitted `false` would leave a stale `true` behind.
    #[serde(default)]
    pub allow_private_network: bool,
    /// Optional per-profile kernel family override; build flavor stays global.
    #[serde(default)]
    pub kernel: Option<zephyr_kernel::KernelKind>,
    /// User-Agent variants requested for subscription refreshes.
    #[serde(default)]
    pub fetch_as: FetchAs,
    // Always write null after a single-UA refresh so raw record merging
    // cannot revive a report from an earlier refresh.
    #[serde(default)]
    pub graft: Option<super::subscription::answers::Report>,
}

/// Machine key file name for persistent storage
const MACHINE_KEY_FILE: &str = ".machine_key";

/// Cached derived key - computed once, used for all encryption/decryption
static DERIVED_KEY: OnceLock<Vec<u8>> = OnceLock::new();

/// Get or create a persistent machine-specific encryption key.
/// Uses multiple hardware fingerprints for enhanced security against VM cloning.
/// Falls back to a randomly generated key persisted to disk if system IDs unavailable.
/// Returns Ok(key) on success, or Err if the key could not be persisted (session-only key).
// A published fallback key can be read after a normal restart. This flag does
// not promise crash durability: its writer syncs file data, but parent-directory
// synchronization is best-effort, including when profiles are on another volume.
static MACHINE_KEY_PERSISTED: AtomicBool = AtomicBool::new(false);

const PERSISTENT_KEY_UNAVAILABLE: &str = concat!(
    "Cannot save encrypted subscription data with a session-only machine key. ",
    "Repair the Zephyr key storage path or its write permissions, ",
    "then restart Zephyr before retrying."
);

pub(super) fn get_machine_key() -> Vec<u8> {
    DERIVED_KEY.get_or_init(compute_machine_key).clone()
}

/// Compute the machine key (expensive operation - use `get_machine_key()` for cached access)
fn compute_machine_key() -> Vec<u8> {
    let mut seed_parts: Vec<String> = Vec::new();

    // Collect system machine ID
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt as _;
        if let Ok(hklm) = winreg::RegKey::predef(winreg::enums::HKEY_LOCAL_MACHINE)
            .open_subkey("SOFTWARE\\Microsoft\\Cryptography")
        {
            if let Ok(guid) = hklm.get_value::<String, _>("MachineGuid") {
                seed_parts.push(guid);
            }
        }
        // Additional Windows fingerprint: Volume serial number of C: drive
        // This adds another factor that changes if the system is cloned
        if let Ok(output) = std::process::Command::new("cmd")
            .args(["/C", "vol C:"])
            .creation_flags(super::CREATE_NO_WINDOW)
            .output()
        {
            let vol_output = String::from_utf8_lossy(&output.stdout);
            // Extract serial number from output like "Volume Serial Number is XXXX-XXXX"
            if let Some(idx) = vol_output.find("Volume Serial Number is ") {
                let serial = &vol_output[idx + 24..];
                if let Some(end) = serial.find('\n') {
                    seed_parts.push(serial[..end].trim().to_owned());
                }
            }
        }
    }
    #[cfg(target_os = "macos")]
    {
        if let Ok(output) = std::process::Command::new("ioreg")
            .arg("-rd1")
            .arg("-c")
            .arg("IOPlatformExpertDevice")
            .output()
        {
            let out_str = String::from_utf8_lossy(&output.stdout);
            if let Some(idx) = out_str.find("IOPlatformUUID") {
                seed_parts.push(out_str[idx..].to_owned());
            }
        }
        // Additional macOS fingerprint: Hardware UUID
        if let Ok(output) = std::process::Command::new("ioreg")
            .arg("-rd1")
            .arg("-c")
            .arg("IOPlatformExpertDevice")
            .arg("-d")
            .arg("1")
            .output()
        {
            let out_str = String::from_utf8_lossy(&output.stdout);
            if let Some(idx) = out_str.find("IOPlatformSerialNumber") {
                if let Some(serial_start) = out_str[idx..].find('"') {
                    let rest = &out_str[idx + serial_start + 1..];
                    if let Some(serial_end) = rest.find('"') {
                        seed_parts.push(rest[..serial_end].to_owned());
                    }
                }
            }
        }
    }
    #[cfg(target_os = "linux")]
    {
        if let Ok(id) = fs::read_to_string("/etc/machine-id") {
            seed_parts.push(id.trim().to_owned());
        }
        // Additional Linux fingerprint: board serial if available
        if let Ok(output) = std::process::Command::new("cat")
            .arg("/sys/class/dmi/id/board_serial")
            .output()
        {
            let board_serial = String::from_utf8_lossy(&output.stdout);
            let trimmed = board_serial.trim();
            if !trimmed.is_empty() && trimmed != "None" && trimmed.len() > 2 {
                seed_parts.push(trimmed.to_owned());
            }
        }
    }

    // Combine all seed parts with process ID for additional uniqueness
    // This adds a session-specific component to prevent cross-session attacks
    let combined_seed = if !seed_parts.is_empty() {
        // Use multiple hardware fingerprints combined
        seed_parts.join("|")
    } else {
        // Fallback: empty seed
        String::new()
    };

    // If we have a system seed, derive a 32-byte key using PBKDF2
    // This ensures consistent key length and proper entropy distribution
    if !combined_seed.is_empty() {
        use pbkdf2::pbkdf2_hmac;
        use sha2::Sha256;

        // Use a fixed salt for key derivation (not secret, just prevents rainbow tables)
        const SALT: &[u8] = b"Zephyr_AES256_Key_Derivation";

        // Derive 32 bytes for AES-256 using PBKDF2-HMAC-SHA256
        // 100,000 iterations provides good security vs performance balance
        let mut derived_key = [0u8; 32];
        pbkdf2_hmac::<Sha256>(combined_seed.as_bytes(), SALT, 100_000, &mut derived_key);

        // Hardware fingerprint-based key is deterministic and stable across restarts
        MACHINE_KEY_PERSISTED.store(true, Ordering::SeqCst);
        return derived_key.to_vec();
    }

    // Fallback: use a persistent random key stored in the app data directory
    // This ensures key consistency across sessions while avoiding hardcoded keys
    // Try platform-specific locations first
    let key_path = {
        #[cfg(target_os = "windows")]
        {
            std::env::var("APPDATA")
                .map(|base| PathBuf::from(base).join("Zephyr").join(MACHINE_KEY_FILE))
                .ok()
        }

        #[cfg(target_os = "macos")]
        {
            std::env::var("HOME")
                .map(|h| {
                    PathBuf::from(h)
                        .join("Library/Application Support/Zephyr")
                        .join(MACHINE_KEY_FILE)
                })
                .ok()
        }

        #[cfg(target_os = "linux")]
        {
            // XDG_CONFIG_HOME takes precedence over ~/.config
            std::env::var("XDG_CONFIG_HOME")
                .map(|base| PathBuf::from(base).join("Zephyr").join(MACHINE_KEY_FILE))
                .ok()
                .or_else(|| {
                    std::env::var("HOME")
                        .map(|h| {
                            PathBuf::from(h)
                                .join(".config/Zephyr")
                                .join(MACHINE_KEY_FILE)
                        })
                        .ok()
                })
        }

        #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
        {
            std::env::var("HOME")
                .map(|h| {
                    PathBuf::from(h)
                        .join(".config/Zephyr")
                        .join(MACHINE_KEY_FILE)
                })
                .ok()
        }
    };

    if let Some(key_path_ref) = key_path {
        // Ensure directory exists with secure permissions
        if let Some(parent) = key_path_ref.parent() {
            if !parent.exists() && fs::create_dir_all(parent).is_ok() {
                // Set directory permissions on Unix
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt as _;
                    let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
                }
            }
        }

        // Try to read existing key
        if key_path_ref.exists() {
            if let Ok(existing_key) = fs::read_to_string(&key_path_ref) {
                let trimmed = existing_key.trim();
                if let Ok(decoded) = hex::decode(trimmed) {
                    if decoded.len() == 32 {
                        MACHINE_KEY_PERSISTED.store(true, Ordering::SeqCst);
                        return decoded;
                    }
                }
            }
        }

        // Generate new random key (32 bytes is sufficient for AES-256)
        let mut key_buf = [0u8; 32];
        rand::rng().fill(&mut key_buf);

        // Persist the key as hex to avoid UTF-8 corruption
        if write_file_secure(&key_path_ref, &hex::encode(key_buf)).is_ok() {
            MACHINE_KEY_PERSISTED.store(true, Ordering::SeqCst);
            return key_buf.to_vec();
        }
    }

    // Absolute last resort: session-only key
    // This is a critical failure - warn user that data will be lost on restart
    emit_error!(
        Core,
        CORE_CRASHED,
        "Could not persist machine key. Encrypted data will be lost on restart!"
    );
    // Session-only key - will not persist
    // Callers should check is_machine_key_persisted() before storing sensitive data
    let mut key_buf = [0u8; 32];
    rand::rng().fill(&mut key_buf);
    key_buf.to_vec()
}

/// Check if the machine key was successfully persisted
/// Returns false if using a session-only key (data will be lost on restart)
#[tauri::command]
pub fn is_machine_key_persisted() -> bool {
    if !MACHINE_KEY_PERSISTED.load(Ordering::SeqCst) {
        let _key = get_machine_key();
    }
    MACHINE_KEY_PERSISTED.load(Ordering::SeqCst)
}

/// Refuse persistent subscription writes before a profile is replaced.
pub(super) fn require_persistent_machine_key() -> Result<(), String> {
    if is_machine_key_persisted() {
        Ok(())
    } else {
        Err(PERSISTENT_KEY_UNAVAILABLE.to_owned())
    }
}

/// A session-only key cannot protect a recovery image across an app restart.
/// Keep the key in the backend. Snapshot encryption authenticates its own
/// format and random identifier, independently of subscription ciphertext.
pub(crate) fn kernel_snapshot_key() -> Option<[u8; 32]> {
    require_persistent_machine_key().ok()?;
    get_machine_key().try_into().ok()
}

/// Encrypt a string using AES-256-GCM with the machine key.
/// Returns base64-encoded ciphertext with version prefix and nonce prepended.
/// Format: "v2:" + nonce (12 bytes) + ciphertext + auth tag (16 bytes)
pub(super) fn obfuscate_string(s: &str) -> Result<String, String> {
    let key_bytes = get_machine_key();
    encrypt_persistent_string(s, &key_bytes, MACHINE_KEY_PERSISTED.load(Ordering::SeqCst))
}

fn encrypt_persistent_string(s: &str, key_bytes: &[u8], persisted: bool) -> Result<String, String> {
    use aes_gcm::{
        aead::{Aead as _, KeyInit as _},
        Aes256Gcm, Nonce,
    };

    if !persisted {
        return Err(PERSISTENT_KEY_UNAVAILABLE.to_owned());
    }

    if key_bytes.len() != 32 {
        return Err(format!(
            "Invalid key length {}, expected 32",
            key_bytes.len()
        ));
    }

    let cipher = Aes256Gcm::new_from_slice(key_bytes)
        .map_err(|e| format!("Failed to initialize AES cipher: {e}"))?;

    let nonce_bytes: [u8; 12] = rand::rng().random();
    let nonce: Nonce<_> = nonce_bytes.into();

    let ciphertext = cipher
        .encrypt(&nonce, s.as_bytes())
        .map_err(|e| format!("AES encryption failed: {e}"))?;

    let mut result = b"v2:".to_vec();
    result.extend(&nonce_bytes);
    result.extend(ciphertext);
    Ok(base64_standard.encode(&result))
}

/// Decrypt a string encrypted with AES-256-GCM.
/// Expects base64-encoded ciphertext with "v2:" prefix.
pub(super) fn deobfuscate_string(s: &str) -> Result<String, String> {
    decrypt_string_with_key(s, get_machine_key)
}

fn decrypt_string_with_key<K: AsRef<[u8]>>(
    s: &str,
    key: impl FnOnce() -> K,
) -> Result<String, String> {
    use aes_gcm::{
        aead::{Aead as _, KeyInit as _},
        Aes256Gcm, Nonce,
    };

    let decoded = base64_standard
        .decode(s.trim_end())
        .map_err(|e| format!("Invalid base64 encoding: {e}"))?;

    if !decoded.starts_with(b"v2:") {
        return Err("Unknown or missing encryption version prefix".to_owned());
    }

    if decoded.len() < 31 {
        return Err("Invalid v2 ciphertext: too short".to_owned());
    }

    let nonce_bytes = decoded
        .get(3..15)
        .ok_or("Invalid ciphertext: missing nonce")?;
    let ciphertext = decoded
        .get(15..)
        .ok_or("Invalid ciphertext: missing data")?;

    let resolved_key = key();
    let key_bytes = resolved_key.as_ref();
    if key_bytes.len() != 32 {
        return Err(format!(
            "Invalid key length {}, expected 32",
            key_bytes.len()
        ));
    }

    let cipher = Aes256Gcm::new_from_slice(key_bytes)
        .map_err(|e| format!("Failed to initialize AES cipher: {e}"))?;

    let nonce: Nonce<_> = nonce_bytes
        .try_into()
        .map_err(|e| format!("Invalid nonce length: {e}"))?;

    let plaintext = cipher
        .decrypt(&nonce, ciphertext)
        .map_err(|e| format!("AES decryption failed - data may be tampered: {e}"))?;

    String::from_utf8(plaintext).map_err(|e| format!("Decrypted data is not valid UTF-8: {e}"))
}

/// Check whether file content is encrypted (starts with base64-encoded "v2:" prefix).
/// The base64 of the 3-byte prefix `v2:` is `djI6`.
///
/// Ciphertext is one standard-base64 line, so content holding anything else
/// (a plaintext YAML profile whose first key happens to start with `djI6`
/// has at least a `:`) is plaintext. Trailing whitespace is tolerated so a
/// ciphertext an editor added a final newline to still counts as encrypted.
#[must_use]
pub fn is_encrypted_content(content: &str) -> bool {
    content.starts_with("djI6")
        && content
            .trim_end()
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'='))
}

/// Read a profile file, automatically decrypting if encrypted.
pub fn read_profile_file(path: &Path) -> Result<String, String> {
    let content = fs::read_to_string(path).map_err(|e| format!("Failed to read config: {e}"))?;
    decode_profile(content)
}

/// Decode the bytes from a confined, version-checked file handle.
pub(crate) fn decode_profile(content: String) -> Result<String, String> {
    if is_encrypted_content(&content) {
        deobfuscate_string(&content)
    } else {
        Ok(content)
    }
}

/// Write a profile file, encrypting if `encrypt` is true.
///
/// Every caller must hold `crate::PROFILE_CRYPTO_TRANSFORM` for the whole
/// read-flag-and-write sequence, and must keep holding it until the content is
/// at its final path. The encryption batch rewrites every profile in the
/// directory, so a write that is not covered by that guard can land between the
/// batch's read of a file and its write of it, and be overwritten with what the
/// batch read.
///
/// The guard deliberately is not taken here: this function is called from
/// inside sequences that already hold it, and `std::sync::Mutex` is not
/// reentrant — taking it here would deadlock those callers against themselves.
pub fn write_profile_file(path: &Path, content: &str, encrypt: bool) -> Result<(), String> {
    let data = encode_profile(content, encrypt)?;
    // Atomic: profiles are read without the transform guard (core start,
    // listings), so an in-place truncate-and-write could be read half-done.
    write_file_secure_atomic(path, &data)
}

pub(super) fn encode_profile(content: &str, encrypt: bool) -> Result<String, String> {
    // A session-only key is gone at the next start, so a profile encrypted with
    // it could never be read again. Write plaintext instead, matching the
    // startup reconciliation, which also leaves profiles plaintext in that case.
    if encrypt && is_machine_key_persisted() {
        obfuscate_string(content)
    } else {
        Ok(content.to_owned())
    }
}

/// Write one profile with the current `encrypt_configs` setting, under the
/// profile-transform guard.
///
/// For callers that write a single file and hold neither lock. The guard is
/// taken before the settings lock, matching every other profile writer.
pub fn save_profile_file(app: &tauri::AppHandle, path: &Path, content: &str) -> Result<(), String> {
    let transform_guard = crate::lock_profile_transform();
    let result = write_profile_file(path, content, authoritative_encrypt_configs(app));
    drop(transform_guard);
    result
}

/// Read-modify-write one profile as a single step under the profile-transform
/// guard.
///
/// `edit` receives the decrypted content and returns the new content, or
/// `None` to leave the file untouched. Holding the guard across the read and
/// the write keeps a concurrent single-file save or an encryption batch from
/// landing in between and being overwritten. Returns whether the file was
/// written.
pub fn update_profile_file(
    app: &tauri::AppHandle,
    path: &Path,
    edit: impl FnOnce(&str) -> Option<String>,
) -> Result<bool, String> {
    let transform_guard = crate::lock_profile_transform();
    edit_profile_file_locked(app, path, edit, transform_guard)
}

/// [`update_profile_file`], waiting at most `wait` for the transform guard
/// (see [`crate::lock_profile_transform_within`]), for the file `resolve` names once the
/// profile-transform guard is held: a rename, which moves the file and the
/// recorded path under that guard, cannot leave the edit a stale path.
/// `resolve` runs under the guard and returns the file to edit, or why
/// there is none.
pub fn update_profile_file_resolved_within(
    app: &tauri::AppHandle,
    wait: std::time::Duration,
    resolve: impl FnOnce() -> Result<std::path::PathBuf, String>,
    edit: impl FnOnce(&str) -> Option<String>,
) -> Result<bool, String> {
    let transform_guard =
        crate::lock_profile_transform_within(wait).ok_or_else(|| PROFILE_BUSY.to_owned())?;
    let path = resolve()?;
    edit_profile_file_locked(app, &path, edit, transform_guard)
}

/// Why [`update_profile_file_resolved_within`] edited nothing: another profile change
/// (encryption, a rename, a delete or another save) still held the profiles
/// when its wait ended.
pub const PROFILE_BUSY: &str =
    "the profiles are busy (being encrypted, decrypted, renamed or saved), try again shortly";

pub(crate) fn edit_profile_file_locked(
    app: &tauri::AppHandle,
    path: &Path,
    edit: impl FnOnce(&str) -> Option<String>,
    transform_guard: std::sync::MutexGuard<'static, ()>,
) -> Result<bool, String> {
    let result = read_profile_file(path).and_then(|current| {
        let Some(updated) = edit(&current) else {
            return Ok(false);
        };
        write_profile_file(path, &updated, authoritative_encrypt_configs(app)).map(|()| true)
    });
    drop(transform_guard);
    result
}

/// The currently authoritative `encrypt_configs` value.
///
/// Read under the settings lock, so a caller that has already acquired the
/// profile-transform guard sees the value that actually won, rather than the one
/// its own patch happened to persist. Without this, a patch whose write was
/// superseded while it waited for the transform lock would still run its own
/// transform and undo the newer one.
///
/// A poisoned lock is recovered: every settings writer edits a clone and
/// publishes it only after `persist_settings` succeeds, so a panicking holder
/// cannot leave a half-applied `encrypt_configs` behind.
#[must_use]
pub fn authoritative_encrypt_configs(app: &tauri::AppHandle) -> bool {
    app.state::<crate::SettingsState>()
        .0
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .encrypt_configs
}

/// Encrypt all plaintext profile YAML files in `profiles_dir`.
/// Files already encrypted (starting with "djI6") are skipped.
/// Returns an error string with the count of failures (does not abort on individual failures).
pub fn encrypt_all_profiles(profiles_dir: &Path) -> Result<(), String> {
    let entries =
        fs::read_dir(profiles_dir).map_err(|e| format!("Failed to read profiles dir: {e}"))?;
    let mut failures = 0u32;
    for entry in entries.flatten() {
        let path = entry.path();
        let is_yaml = path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("yaml") || ext.eq_ignore_ascii_case("yml"));
        if !is_yaml || !path.is_file() {
            continue;
        }
        let content = match fs::read_to_string(&path) {
            Ok(c) => c,
            Err(e) => {
                crate::emit_warn!(
                    Config,
                    CONFIG_ENCRYPT_READ_FAILED,
                    "encrypt: skip {}: {e}",
                    path.display()
                );
                failures += 1;
                continue;
            }
        };
        if is_encrypted_content(&content) {
            continue; // already encrypted
        }
        match obfuscate_string(&content) {
            Ok(encrypted) => {
                if let Err(e) = write_file_secure_atomic(&path, &encrypted) {
                    crate::emit_warn!(
                        Config,
                        CONFIG_ENCRYPT_WRITE_FAILED,
                        "encrypt: write {}: {e}",
                        path.display()
                    );
                    failures += 1;
                }
            }
            Err(e) => {
                crate::emit_warn!(
                    Config,
                    CONFIG_ENCRYPT_FAILED,
                    "encrypt: encrypt {}: {e}",
                    path.display()
                );
                failures += 1;
            }
        }
    }
    if failures > 0 {
        Err(format!("{failures} file(s) failed to encrypt"))
    } else {
        Ok(())
    }
}

/// Decrypt all encrypted profile YAML files in `profiles_dir`.
/// Files not encrypted (not starting with "djI6") are skipped.
/// Returns an error string with the count of failures (does not abort on individual failures),
/// plus the paths the sanitizer refused to write: a refused profile
/// stays encrypted on disk, and the caller must not leave it in the
/// profiles dir — it would decrypt onto disk as-is the next time
/// encryption is off. An imported profile that cannot be read,
/// decrypted, or written back is refused the same way: its content
/// is unverified, and leaving it would let it decrypt onto disk
/// as-is later. Callers that pass `None` never get refusals
/// back (nothing is sanitized), so they may ignore the second value.
///
/// `sanitize` names the files whose decrypted content is sanitized
/// (see `sanitize_decrypted_profile`): pass `Some` with the files
/// this import delivered — an imported encrypted profile arrives as
/// an opaque base64 scalar the staging sanitizer cannot see through,
/// so its decrypted content must not land on disk unsanitized. Pass
/// `None` for every other caller (encryption toggle, startup
/// reconciliation): the content is the user's own profile, encrypted
/// from disk as-is, and sanitizing it would strip keys the user
/// configured and discard ordinary comments. Files not in the set
/// are decrypted as-is. When encryption is on, the import reconcile
/// never decrypts, so the same guarantee is provided by
/// `sanitize_imported_encrypted_profiles` instead (decrypt, sanitize,
/// re-encrypt in place).
pub fn decrypt_all_profiles(
    profiles_dir: &Path,
    sanitize: Option<&std::collections::HashSet<PathBuf>>,
) -> (Result<(), String>, Vec<PathBuf>) {
    decrypt_all_profiles_with(profiles_dir, sanitize, deobfuscate_string)
}

fn decrypt_all_profiles_with(
    profiles_dir: &Path,
    sanitize: Option<&std::collections::HashSet<PathBuf>>,
    decrypt: impl Fn(&str) -> Result<String, String>,
) -> (Result<(), String>, Vec<PathBuf>) {
    let entries = match fs::read_dir(profiles_dir) {
        Ok(entries) => entries,
        Err(e) => return (Err(format!("Failed to read profiles dir: {e}")), Vec::new()),
    };
    let mut failures = 0u32;
    let mut refused: Vec<PathBuf> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let is_yaml = path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("yaml") || ext.eq_ignore_ascii_case("yml"));
        if !is_yaml || !path.is_file() {
            continue;
        }
        // Whether this file is one the import delivered: only those
        // are sanitized, and only those are refused (quarantined by
        // the caller) when a step fails — a pre-existing profile
        // that cannot be read or decrypted stays encrypted on disk,
        // as before. Computed before the read: a file that cannot be
        // read at all still has to be refused, and its content is
        // unknown by then.
        let sanitize_this = sanitize.is_some_and(|set| set.contains(&path));
        let content = match fs::read_to_string(&path) {
            Ok(c) => c,
            Err(e) => {
                crate::emit_warn!(
                    Config,
                    CONFIG_DECRYPT_READ_FAILED,
                    "decrypt: skip {}: {e}",
                    path.display()
                );
                failures += 1;
                if sanitize_this {
                    refused.push(path);
                }
                continue;
            }
        };
        if !is_encrypted_content(&content) {
            continue; // already plaintext
        }
        match decrypt(&content) {
            Ok(decrypted) => {
                // The import staging sanitizer skips encrypted profiles
                // (they arrive as an opaque base64 scalar), so without
                // this the decrypted content would land on disk
                // unsanitized while every plaintext import is stripped.
                // Unparsable content is refused, not written as-is:
                // a multi-document document fails to parse as a whole
                // yet its first document can carry a dangerous key,
                // which would bypass the sanitizer and land on disk.
                // Refusing leaves the profile encrypted, so no
                // unsanitized content is ever written. Only files the
                // import delivered are sanitized; pre-existing profiles
                // decrypt as-is (see the `sanitize` parameter).
                let to_write = if sanitize_this {
                    if let Some(clean) = sanitize_decrypted_profile(&decrypted) {
                        clean
                    } else {
                        crate::emit_warn!(
                            Config,
                            CONFIG_DECRYPT_FAILED,
                            "decrypt: refusing to write unparsable decrypted profile {}",
                            path.display()
                        );
                        failures += 1;
                        refused.push(path);
                        continue;
                    }
                } else {
                    decrypted
                };
                if let Err(e) = write_file_secure_atomic(&path, &to_write) {
                    crate::emit_warn!(
                        Config,
                        CONFIG_DECRYPT_WRITE_FAILED,
                        "decrypt: write {}: {e}",
                        path.display()
                    );
                    failures += 1;
                    // The encrypted original is still on disk: refuse
                    // it like the other failures, or it would decrypt
                    // onto disk as-is the next time encryption is off.
                    if sanitize_this {
                        refused.push(path.clone());
                    }
                }
            }
            Err(e) => {
                crate::emit_warn!(
                    Config,
                    CONFIG_DECRYPT_FAILED,
                    "decrypt: decrypt {}: {e}",
                    path.display()
                );
                failures += 1;
                if sanitize_this {
                    refused.push(path);
                }
            }
        }
    }
    (
        if failures > 0 {
            Err(format!("{failures} file(s) failed to decrypt"))
        } else {
            Ok(())
        },
        refused,
    )
}

/// Sanitize imported encrypted profiles in place, for the encryption-on
/// import path: the staging sanitizer cannot see through the base64
/// scalar, and the reconcile encryption branch never decrypts, so
/// without this an imported encrypted profile would sit on disk
/// unsanitized until encryption is turned off — and then decrypt onto
/// disk as-is (see `decrypt_all_profiles`). For each file in
/// `imported`, decrypt it, sanitize the plaintext, and re-encrypt it
/// when the sanitizer changed anything; a file the sanitizer cannot
/// parse is left encrypted and warned about, never written plaintext.
/// Plaintext files are untouched: staging already sanitized them.
/// Returns the files that could not be sanitized (empty when all
/// went through): the caller must not leave those in the profiles
/// dir — they would decrypt onto disk as-is — so it quarantines
/// them instead of warning and continuing.
#[must_use]
pub fn sanitize_imported_encrypted_profiles(
    imported: &std::collections::HashSet<PathBuf>,
) -> Vec<PathBuf> {
    let mut failures: Vec<PathBuf> = Vec::new();
    #[allow(clippy::iter_over_hash_type)]
    for path in imported {
        if !path.is_file() {
            continue;
        }
        let content = match fs::read_to_string(path) {
            Ok(c) => c,
            Err(e) => {
                crate::emit_warn!(
                    Config,
                    CONFIG_DECRYPT_READ_FAILED,
                    "sanitize-import: skip {}: {e}",
                    path.display()
                );
                failures.push(path.clone());
                continue;
            }
        };
        if !is_encrypted_content(&content) {
            continue; // plaintext: staging already sanitized it
        }
        match deobfuscate_string(&content) {
            Ok(decrypted) => {
                let Some(clean) = sanitize_decrypted_profile(&decrypted) else {
                    crate::emit_warn!(
                        Config,
                        CONFIG_DECRYPT_FAILED,
                        "sanitize-import: refusing to rewrite unparsable encrypted profile {}",
                        path.display()
                    );
                    failures.push(path.clone());
                    continue;
                };
                if clean == decrypted {
                    continue;
                }
                match obfuscate_string(&clean) {
                    Ok(encrypted) => {
                        if let Err(e) = write_file_secure_atomic(path, &encrypted) {
                            crate::emit_warn!(
                                Config,
                                CONFIG_DECRYPT_WRITE_FAILED,
                                "sanitize-import: write {}: {e}",
                                path.display()
                            );
                            failures.push(path.clone());
                        }
                    }
                    Err(e) => {
                        crate::emit_warn!(
                            Config,
                            CONFIG_DECRYPT_FAILED,
                            "sanitize-import: encrypt {}: {e}",
                            path.display()
                        );
                        failures.push(path.clone());
                    }
                }
            }
            Err(e) => {
                crate::emit_warn!(
                    Config,
                    CONFIG_DECRYPT_FAILED,
                    "sanitize-import: decrypt {}: {e}",
                    path.display()
                );
                failures.push(path.clone());
            }
        }
    }
    failures
}

/// Strip dangerous keys from a freshly decrypted profile, mirroring
/// the import staging sanitizer (which cannot see through the
/// encryption). A clean document is returned untouched, so its
/// comments survive; only a document the sanitizer rewrites is
/// re-serialized, with the subscription URL / info lines kept like
/// the staging does. Returns `None` when the content cannot be
/// parsed (or re-serialized after a rewrite): the caller must refuse
/// the write, because an unparsable document — a multi-document
/// input, for example — can still carry a dangerous key in its
/// first document.
fn sanitize_decrypted_profile(decrypted: &str) -> Option<String> {
    let Ok(mut value) = serde_yaml::from_str::<serde_yaml::Value>(decrypted) else {
        return None;
    };
    // A tagged root (e.g. `!profile` on a mapping) parses as a Tagged
    // value, not a Mapping: sanitize the tagged document itself.
    let mut target = &mut value;
    while let serde_yaml::Value::Tagged(tagged) = target {
        target = &mut tagged.value;
    }
    if !matches!(
        target,
        serde_yaml::Value::Mapping(_) | serde_yaml::Value::Sequence(_)
    ) {
        return Some(decrypted.to_owned());
    }
    let before = target.clone();
    zephyr_core::config::sanitizer::remove_dangerous_keys_internal_pub(target, false);
    if *target == before {
        return Some(decrypted.to_owned());
    }
    let Ok(serialized) = serde_yaml::to_string(&value) else {
        return None;
    };
    Some(crate::backup::preserve_subscription_comments(
        decrypted, serialized,
    ))
}

// ── Metadata concurrency ────────────────────────────────────────────────

/// Coarse-grained lock serializing all metadata read-modify-write sequences.
///
/// Prevents Lost Update races between user-initiated Tauri commands
/// (`update_config_url`, `delete_config`, `rename_config`, …) and the
/// background subscription scheduler (`download_sub_inner`).
///
/// The lock serializes metadata load-modify-save sequences and may be held
/// across synchronous file operations that are part of the transaction
/// (e.g., `save_metadata`, directory scans in `cleanup_metadata_cache`,
/// file renames in `rename_config` and `download_sub_inner`). It must
/// **never** be held across `.await` points.
///
/// # Poison safety
/// Recovers from poison via [`PoisonError::into_inner`], consistent with
/// the rest of the codebase — a panic in one command does not permanently
/// disable configuration management.
static METADATA_LOCK: Mutex<()> = Mutex::new(());

/// Acquire the global metadata lock.
///
/// The returned guard is dropped automatically at the end of the enclosing
/// scope. **Never hold it across `.await` points** — `std::sync::MutexGuard`
/// is `!Send`, so the compiler will reject that.
pub(crate) fn lock_metadata() -> std::sync::MutexGuard<'static, ()> {
    METADATA_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// # Concurrency
///
/// Safe to call without [`lock_metadata`] for read-only access (atomic
/// write ensures no torn reads). Must hold [`lock_metadata`] if the loaded
/// data will be modified and saved back to disk.
pub(super) fn read_metadata_raw(
    paths: &AppPaths,
) -> Result<Option<(serde_json::Value, bool)>, String> {
    let selected = read_metadata_raw_once(paths);
    if !matches!(selected, Ok(Some(_))) {
        // A concurrent atomic save can repair the primary and retire the
        // backup between our two reads. Retry the primary once in that case.
        if let Ok(bytes) = fs::read(paths.profiles_dir.join("metadata.json")) {
            if let Ok(primary) = parse_metadata_raw(&bytes) {
                return Ok(Some((primary, false)));
            }
        }
    }
    selected
}

fn read_metadata_raw_once(paths: &AppPaths) -> Result<Option<(serde_json::Value, bool)>, String> {
    let meta_path = paths.profiles_dir.join("metadata.json");
    let (content, recovered_missing, primary_read_error) = match fs::read(&meta_path) {
        Ok(content) => (content, false, None),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            match fs::read(paths.profiles_dir.join("metadata.json.bak")) {
                Ok(backup) => (backup, true, None),
                Err(missing) if missing.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                Err(backup_error) => {
                    return Err(format!("Failed to read metadata backup: {backup_error}"));
                }
            }
        }
        Err(error) => {
            let primary = format!("Failed to read metadata: {error}");
            let backup = fs::read(paths.profiles_dir.join("metadata.json.bak"))
                .map_err(|_backup_error| primary.clone())?;
            (backup, true, Some(primary))
        }
    };
    let selected = match parse_metadata_raw(&content) {
        Ok(value) => (value, recovered_missing),
        Err(error) if recovered_missing => return Err(primary_read_error.unwrap_or(error)),
        Err(_) if has_unsupported_family(&content) => {
            // A newer family may be valid for another build. A stale backup
            // cannot authorize overwriting it or silently clearing its choice.
            return Err("Unknown profile kernel family".to_owned());
        }
        Err(primary) => {
            let backup = fs::read(paths.profiles_dir.join("metadata.json.bak"))
                .map_err(|error| format!("{primary}; metadata backup unavailable: {error}"))?;
            (parse_metadata_raw(&backup)?, true)
        }
    };
    Ok(Some(selected))
}

fn has_unsupported_family(bytes: &[u8]) -> bool {
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(bytes) else {
        return false;
    };
    let records = value
        .get("configs")
        .or_else(|| value.get(0))
        .and_then(serde_json::Value::as_object);
    records.is_some_and(|configs| {
        configs.values().any(|record| {
            record
                .get("kernel")
                .or_else(|| record.get(6))
                .is_some_and(|kind| {
                    !kind.is_null()
                        && serde_json::from_value::<zephyr_kernel::KernelKind>(kind.clone())
                            .is_err()
                })
        })
    })
}

fn parse_metadata_raw(bytes: &[u8]) -> Result<serde_json::Value, String> {
    serde_json::from_slice::<ProfilesMetadata>(bytes)
        .map_err(|error| format!("Failed to read typed metadata: {error}"))?;
    let mut value: serde_json::Value = serde_json::from_slice(bytes)
        .map_err(|error| format!("Failed to parse metadata: {error}"))?;
    if let Some(fields) = value.as_array_mut() {
        let configs = fields
            .first_mut()
            .ok_or("Metadata has no configs field")?
            .take();
        value = serde_json::json!({ "configs": configs });
    }
    if !value
        .get("configs")
        .is_some_and(serde_json::Value::is_object)
    {
        return Err("Metadata configs must be an object".to_owned());
    }
    Ok(value)
}

/// Select the same recoverable document as raw mutations, then decode secrets
/// for callers that use subscription URLs and usage data.
pub(super) fn load_metadata(paths: &AppPaths) -> ProfilesMetadata {
    load_metadata_strict(paths).unwrap_or_else(|_error| {
        emit_warn!(
            Core,
            CORE_CRASHED,
            "Metadata unavailable. Using default metadata."
        );
        ProfilesMetadata::default()
    })
}

pub(super) fn load_metadata_strict(paths: &AppPaths) -> Result<ProfilesMetadata, String> {
    let mut meta = read_metadata_raw(paths).and_then(|document| {
        let Some((raw, recovered)) = document else {
            return Ok(ProfilesMetadata::default());
        };
        if recovered {
            emit_warn!(
                Core,
                CORE_CRASHED,
                "Primary metadata was missing or invalid; read from backup"
            );
        }
        serde_json::from_value::<ProfilesMetadata>(raw)
            .map_err(|error| format!("Failed to decode metadata: {error}"))
    })?;
    decode_listing_fields(&mut meta);
    Ok(meta)
}

fn decode_listing_fields(meta: &mut ProfilesMetadata) {
    #[allow(clippy::iter_over_hash_type)]
    for config in meta.configs.values_mut() {
        if let Some(url) = &config.url {
            if !url.starts_with("http") {
                config.url = deobfuscate_string(url).ok();
            }
        }
        if let Some(info) = &config.sub_info {
            if !info.contains(';') {
                config.sub_info = deobfuscate_string(info).ok();
            }
        }
    }
}

/// A partial view never escapes into a writer, scheduler or launch policy.
/// Keep invalid keys in alias resolution so a stale alias cannot fill in a
/// damaged profile's URL or make its kernel look inherited.
#[derive(Default)]
pub(super) struct ListingMetadata {
    data: ProfilesMetadata,
    unavailable: std::collections::BTreeSet<String>,
}

impl ListingMetadata {
    pub(super) fn read(paths: &AppPaths) -> Option<Self> {
        if let Ok(data) = load_metadata_strict(paths) {
            return Some(Self {
                data,
                ..Self::default()
            });
        }
        let bytes = fs::read(paths.profiles_dir.join("metadata.json")).ok()?;
        let mut raw = serde_json::from_slice::<serde_json::Value>(&bytes).ok()?;
        let configs = if raw.is_array() {
            raw.get_mut(0)
        } else {
            raw.get_mut("configs")
        }?;
        let records = std::mem::take(configs.as_object_mut()?);
        let mut listing = Self::default();
        for (name, value) in records {
            let record = serde_json::from_value(value).unwrap_or_else(|_invalid| {
                listing.unavailable.insert(name.clone());
                ConfigMetadata::default()
            });
            listing.data.configs.insert(name, record);
        }
        decode_listing_fields(&mut listing.data);
        Some(listing)
    }

    pub(super) fn lookup(
        &self,
        profiles_dir: &Path,
        name: &str,
    ) -> Option<Option<&ConfigMetadata>> {
        let Some(key) = metadata_key_for_config(&self.data, profiles_dir, name) else {
            return Some(None);
        };
        (!self.unavailable.contains(key)).then(|| self.data.configs.get(key))
    }
}

/// # Concurrency
///
/// Callers must hold [`lock_metadata`] before calling this function
/// to prevent Lost Update races.
#[cfg(test)]
pub(super) fn save_metadata(paths: &AppPaths, meta: &ProfilesMetadata) -> Result<(), String> {
    let mut obf_meta = ProfilesMetadata::default();
    #[allow(clippy::iter_over_hash_type)]
    for (k, v) in &meta.configs {
        obf_meta.configs.insert(
            k.clone(),
            ConfigMetadata {
                url: v.url.as_deref().map(obfuscate_string).transpose()?,
                sub_info: v.sub_info.as_deref().map(obfuscate_string).transpose()?,
                last_updated: v.last_updated,
                auto_update_interval: v.auto_update_interval,
                // user_agent is not sensitive — store as-is (no obfuscation)
                user_agent: v.user_agent.clone(),
                allow_private_network: v.allow_private_network,
                fetch_as: v.fetch_as,
                graft: v.graft,
                kernel: v.kernel,
            },
        );
    }

    let meta_path = paths.profiles_dir.join("metadata.json");
    let data = serde_json::to_string_pretty(&obf_meta)
        .map_err(|e| format!("Failed to serialize metadata: {e}"))?;

    // The atomic writer already retries replacement. An error leaves the
    // previous file intact; no in-place write or backup restoration is needed.
    write_file_secure_atomic(&meta_path, &data)
        .map_err(|error| format!("Failed to persist metadata: {error}"))?;
    retire_metadata_backup(paths);
    Ok(())
}

pub(super) fn retire_metadata_backup(paths: &AppPaths) {
    if let Err(error) = fs::remove_file(paths.profiles_dir.join("metadata.json.bak")) {
        if error.kind() != std::io::ErrorKind::NotFound {
            emit_warn!(
                Core,
                CORE_CRASHED,
                "Metadata saved, but its stale recovery backup could not be removed: {error}"
            );
        }
    }
}

/// Whether a metadata key still names a profile file on disk.
/// The filesystem decides the match (see [`cleanup_metadata_cache`]):
/// a key stored under one spelling still names the file on disk
/// under another on a case-insensitive volume, and names nothing on
/// a case-sensitive one. Only the exact `run_config.yaml` is the
/// generated runtime file; it carries no subscription metadata.
/// Only a direct filename counts: a key carrying a path (such as
/// `../outside.yaml`) names no managed profile even when that file
/// exists. A symlink to a directory does not count either: the
/// listing hides it, so keeping its metadata would attach stale
/// subscription data to a regular profile created under the same
/// name later. A dangling symlink still counts: its target may
/// return, and the metadata keeps the subscription alive meanwhile.
#[allow(clippy::filetype_is_file)]
// `is_file()` is deliberate here: only a regular file or a symlink
// (including a dangling one) counts as a profile. `!is_dir()`, the
// lint's suggestion, would also admit fifos, sockets, and devices.
fn key_names_existing_profile(profiles_dir: &Path, key: &str) -> bool {
    if key == "run_config.yaml" {
        return false;
    }
    if Path::new(key).file_name().and_then(std::ffi::OsStr::to_str) != Some(key) {
        return false;
    }
    let is_yaml = Path::new(key)
        .extension()
        .and_then(std::ffi::OsStr::to_str)
        .is_some_and(|ext| ext.eq_ignore_ascii_case("yaml") || ext.eq_ignore_ascii_case("yml"));
    if !is_yaml {
        return false;
    }
    match profiles_dir.join(key).symlink_metadata() {
        Ok(meta) => {
            let ft = meta.file_type();
            if ft.is_file() {
                return true;
            }
            if !ft.is_symlink() {
                return false;
            }
            // A link whose target cannot be read is still a config:
            // only a confirmed absence (NotFound) means the target is
            // gone. A transient I/O failure must not let the cleanup
            // drop the entry — the config is still on disk.
            match profiles_dir.join(key).metadata() {
                Ok(target) => target.is_file(),
                Err(_) => true,
            }
        }
        // Same rule for the link itself: any error other than NotFound
        // (a transient loss of access to the directory, an I/O
        // failure) keeps the entry — treating it as absent would let
        // the cleanup delete the metadata of a config that is still
        // there.
        Err(e) => e.kind() != std::io::ErrorKind::NotFound,
    }
}

/// Find the metadata entry for a profile file, preferring the exact
/// key and falling back to a case variant that names the same file.
/// The cleanup keeps a key stored under a different spelling than
/// the file on disk (see [`key_names_existing_profile`]), but a
/// plain exact lookup would miss it and the listing would hide the
/// profile's saved URL, update interval, and User-Agent. On a
/// case-sensitive volume the two spellings are distinct files, so
/// the fallback only counts when the filesystem resolves both to
/// the same entry.
pub(super) fn metadata_for_config<'a>(
    metadata: &'a ProfilesMetadata,
    profiles_dir: &Path,
    name: &str,
) -> Option<&'a ConfigMetadata> {
    metadata_key_for_config(metadata, profiles_dir, name).and_then(|key| metadata.configs.get(key))
}

/// The key [`metadata_for_config`] resolves to, for callers that
/// update the entry instead of only reading it (an edit that inserts
/// under the request spelling would otherwise leave a second record
/// beside the existing one, and the listing would prefer the new,
/// empty one). The fallback compares canonicalized paths, not
/// lowercased spellings: on macOS a composed (`café.yaml`, NFC)
/// and a decomposed (`café.yaml`, NFD) name point at the same file
/// but lowercase to different strings, so a lowercase pre-filter
/// would skip the very key the canonical comparison could match.
pub(super) fn metadata_key_for_config<'a>(
    metadata: &'a ProfilesMetadata,
    profiles_dir: &Path,
    name: &str,
) -> Option<&'a str> {
    if let Some((key, _)) = metadata.configs.get_key_value(name) {
        // An exact hit is a stale alias when the file's on-disk
        // spelling differs and names the same file: the alias is left
        // over from an earlier spelling, and the on-disk record is the
        // current one (the listing and the scheduler both read that
        // spelling). Fall through to the canonical fallback below,
        // which prefers the on-disk spelling — otherwise an overwrite
        // under the alias spelling would preserve the alias's stale
        // URL and interval, and the retain after it would delete the
        // current record. A symlink exact hit is not an alias: the
        // link is its own subscription, so it still returns at once.
        let on_disk = super::config_manager::actual_entry_name(profiles_dir, name);
        let stale_alias = !profiles_dir
            .join(name)
            .symlink_metadata()
            .is_ok_and(|m| m.file_type().is_symlink())
            && on_disk.as_str() != name
            && metadata.configs.contains_key(&on_disk);
        if !stale_alias {
            return Some(key.as_str());
        }
    }
    // A symlink entry resolves to its target: without this guard,
    // `alias.yaml -> target.yaml` would match the target's metadata key,
    // and URL/interval updates meant for the alias would be written into
    // the target's record instead — the alias would never get its own.
    // So a symlink never falls through to the canonical fallback below;
    // instead its own stored spelling is resolved (a request may differ
    // in case or normalization) and only a record under that spelling
    // counts. The target's metadata is never claimed this way, because
    // `actual_entry_name` returns the link's own spelling, not the
    // target's. Only regular files go through the canonical fallback
    // (NFC/NFD spellings of the same file still match; they are not
    // symlinks).
    if profiles_dir
        .join(name)
        .symlink_metadata()
        .is_ok_and(|m| m.file_type().is_symlink())
    {
        let on_disk = super::config_manager::actual_entry_name(profiles_dir, name);
        return metadata
            .configs
            .get_key_value(&on_disk)
            .map(|(key, _)| key.as_str());
    }
    let resolved = profiles_dir.join(name).canonicalize().ok()?;
    let on_disk = super::config_manager::actual_entry_name(profiles_dir, name);
    metadata
        .configs
        .keys()
        .filter_map(|key| {
            // A candidate that is itself a symlink is a different
            // config, not a spelling of this file: without this, a
            // metadata record filed under `alias.yaml` would be
            // claimed by a lookup for its `target.yaml` (the same
            // guard as the query-name check above, on the other side).
            if profiles_dir
                .join(key)
                .symlink_metadata()
                .is_ok_and(|m| m.file_type().is_symlink())
            {
                return None;
            }
            let key_resolved = profiles_dir.join(key).canonicalize().ok()?;
            (key_resolved == resolved).then_some(key.as_str())
        })
        .min_by(|a, b| {
            // The on-disk spelling is the profile the listing and the
            // scheduler read; any other spelling is an alias left over
            // from an earlier spelling. Between aliases, the smallest
            // spelling wins deterministically — a `HashMap` scan would
            // pick a different one per process.
            match (*a == on_disk.as_str(), *b == on_disk.as_str()) {
                (true, false) => std::cmp::Ordering::Less,
                (false, true) => std::cmp::Ordering::Greater,
                _ => a.cmp(b),
            }
        })
}

/// Clean up metadata entries for configs that no longer exist on disk.
///
/// Acquires the metadata lock for the entire scan-modify-save sequence.
/// The directory scan is performed under the lock to prevent TOCTOU races:
/// if the scan were outside the lock, a concurrent writer could create a file
/// between the scan and the metadata modification, causing its entry to be
/// erroneously removed.
pub(super) fn cleanup_metadata_cache(paths: &AppPaths) {
    let _guard = lock_metadata();
    if let Err(error) = cleanup_metadata_cache_locked(paths) {
        emit_warn!(Core, CORE_CRASHED, "Failed to clean metadata: {error}");
    }
}

fn cleanup_metadata_cache_locked(paths: &AppPaths) -> Result<(), String> {
    let Some((mut metadata, _recovered)) = read_metadata_raw(paths)? else {
        return Ok(());
    };
    let configs = metadata
        .get_mut("configs")
        .and_then(serde_json::Value::as_object_mut)
        .ok_or("Metadata configs must be an object")?;
    let before = configs.len();

    // Remove metadata entries for deleted configs. A key names a file
    // the way the filesystem does: ask the filesystem, not the
    // platform. Assuming macOS is case-insensitive would retain a
    // deleted profile's metadata on a case-sensitive volume (and a
    // later update could use its stale URL to recreate the profile).
    // `symlink_metadata` resolves the name case-insensitively on a
    // case-insensitive volume and exactly on a case-sensitive one,
    // and it sees a dangling symlink as a present entry. The scan
    // runs under the lock, so a concurrent writer cannot create a
    // file between the check and the metadata save. Directories are
    // not profiles.
    configs.retain(|name, _| key_names_existing_profile(&paths.profiles_dir, name));
    if configs.len() != before {
        let content = serde_json::to_string_pretty(&metadata).map_err(|error| error.to_string())?;
        write_file_secure_atomic(&paths.profiles_dir.join("metadata.json"), &content)?;
        retire_metadata_backup(paths);
    }
    Ok(())
}

// ── Test-only wrappers ─────────────────────────────────────────────────────

#[cfg(test)]
#[allow(
    clippy::needless_borrows_for_generic_args,
    clippy::indexing_slicing,
    clippy::missing_const_for_fn
)]
pub mod test_helpers {
    use super::*;

    /// Encrypt a string with AES-256-GCM using an explicit key (test-only)
    /// so that tests do not depend on machine state.
    #[must_use]
    pub fn obfuscate_with_key(plaintext: &str, key: &[u8]) -> String {
        use aes_gcm::{
            aead::{Aead as _, KeyInit as _},
            Aes256Gcm, Nonce,
        };

        if key.len() != 32 {
            return String::new();
        }

        let cipher = match Aes256Gcm::new_from_slice(key) {
            Ok(c) => c,
            Err(_) => return String::new(),
        };

        let nonce_bytes: [u8; 12] = rand::rng().random();
        let nonce: Nonce<_> = nonce_bytes.into();

        match cipher.encrypt(&nonce, plaintext.as_bytes()) {
            Ok(ciphertext) => {
                let mut result = b"v2:".to_vec();
                result.extend(&nonce_bytes);
                result.extend(ciphertext);
                base64_standard.encode(&result)
            }
            Err(_) => String::new(),
        }
    }

    /// Decrypt a string encrypted with AES-256-GCM using an explicit key (test-only).
    #[must_use]
    pub fn deobfuscate_with_key(ciphertext: &str, key: &[u8]) -> String {
        try_deobfuscate_with_key(ciphertext, key).unwrap_or_default()
    }

    /// Keep decryption failures distinct from valid empty fixture content.
    pub fn try_deobfuscate_with_key(ciphertext: &str, key: &[u8]) -> Result<String, String> {
        super::decrypt_string_with_key(ciphertext, || key)
    }

    /// Derive a deterministic 32-byte key from a machine-id string using PBKDF2 (test-only).
    /// Mirrors the production key-derivation logic so tests can verify determinism
    /// without touching real hardware fingerprints.
    #[must_use]
    pub fn derive_key(machine_id: &str) -> [u8; 32] {
        use pbkdf2::pbkdf2_hmac;
        use sha2::Sha256;

        const SALT: &[u8] = b"Zephyr_AES256_Key_Derivation";
        let mut derived_key = [0u8; 32];
        pbkdf2_hmac::<Sha256>(machine_id.as_bytes(), SALT, 100_000, &mut derived_key);
        derived_key
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::test_helpers::*;
    use rand::RngExt as _;

    fn random_test_key() -> [u8; 32] {
        rand::rng().random()
    }

    #[test]
    fn persistent_encryption_rejects_a_session_only_key() {
        let key = random_test_key();
        let error = super::encrypt_persistent_string("subscription", &key, false).unwrap_err();
        assert!(error.contains("session-only machine key"));
        assert!(error.contains("restart Zephyr"));
        let encrypted = super::encrypt_persistent_string("subscription", &key, true).unwrap();
        assert_eq!(deobfuscate_with_key(&encrypted, &key), "subscription");
    }

    /// Whether `dir` tells apart filenames that differ only by case.
    /// Probed at runtime, not by OS: the CI macOS runner's APFS
    /// volume is case-insensitive, so `foo.yaml` and `FOO.yaml` are
    /// one file there, while a case-sensitive volume holds both.
    fn dir_is_case_sensitive(dir: &std::path::Path) -> bool {
        let probe = dir.join("zephyr_case_probe");
        let _ = std::fs::create_dir_all(&probe);
        let _ = std::fs::write(probe.join("probe.yaml"), b"");
        let _ = std::fs::write(probe.join("PROBE.yaml"), b"");
        let count = std::fs::read_dir(&probe)
            .map(std::iter::Iterator::count)
            .unwrap_or(0);
        let _ = std::fs::remove_dir_all(&probe);
        count >= 2
    }

    #[test]
    fn test_encrypt_decrypt_roundtrip() {
        let key = random_test_key();
        let plaintext = "Hello, World!";
        let encrypted = obfuscate_with_key(plaintext, &key);
        assert_ne!(encrypted, plaintext);
        let decrypted = deobfuscate_with_key(&encrypted, &key);
        assert_eq!(decrypted, plaintext);
    }

    #[test]
    fn test_encrypt_empty_string() {
        let key = random_test_key();
        let encrypted = obfuscate_with_key("", &key);
        let decrypted = deobfuscate_with_key(&encrypted, &key);
        assert_eq!(decrypted, "");
    }

    #[test]
    fn test_encrypt_long_string() {
        let key = random_test_key();
        let plaintext = "a".repeat(10000);
        let encrypted = obfuscate_with_key(&plaintext, &key);
        let decrypted = deobfuscate_with_key(&encrypted, &key);
        assert_eq!(decrypted, plaintext);
    }

    #[test]
    fn test_encrypt_unicode() {
        let key = random_test_key();
        let plaintext =
            "\u{4f60}\u{597d}\u{4e16}\u{754c} \u{1f30d} \u{3053}\u{3093}\u{306b}\u{3061}\u{306f}";
        let encrypted = obfuscate_with_key(plaintext, &key);
        let decrypted = deobfuscate_with_key(&encrypted, &key);
        assert_eq!(decrypted, plaintext);
    }

    #[test]
    fn test_encrypt_produces_different_ciphertexts() {
        let key = random_test_key();
        let plaintext = "same input";
        let e1 = obfuscate_with_key(plaintext, &key);
        let e2 = obfuscate_with_key(plaintext, &key);
        assert_ne!(e1, e2);
    }

    #[test]
    fn test_decrypt_wrong_key_fails() {
        let key1 = random_test_key();
        let mut key2 = key1;
        key2[0] ^= 0xFF;
        let plaintext = "secret data";
        let encrypted = obfuscate_with_key(plaintext, &key1);
        let decrypted = deobfuscate_with_key(&encrypted, &key2);
        assert_ne!(decrypted, plaintext);
    }

    #[test]
    fn test_decrypt_wrong_key_returns_empty() {
        let key1 = random_test_key();
        let mut key2 = key1;
        key2[0] ^= 0xFF;
        let plaintext = "secret data";
        let encrypted = obfuscate_with_key(plaintext, &key1);
        let decrypted = deobfuscate_with_key(&encrypted, &key2);
        assert_eq!(decrypted, "");
    }

    #[test]
    fn test_decrypt_invalid_base64() {
        let key = random_test_key();
        let decrypted = deobfuscate_with_key("not-valid-base64!!!", &key);
        assert_eq!(decrypted, "");
    }

    #[test]
    fn test_decrypt_garbage_input() {
        let key = random_test_key();
        let decrypted = deobfuscate_with_key("", &key);
        assert_eq!(decrypted, "");
    }

    #[test]
    fn test_derive_key_deterministic() {
        let machine_id: String = rand::rng()
            .sample_iter(rand::distr::Alphanumeric)
            .take(16)
            .map(char::from)
            .collect();
        let k1 = derive_key(&machine_id);
        let k2 = derive_key(&machine_id);
        assert_eq!(k1, k2);
    }

    #[test]
    fn test_derive_key_different_inputs() {
        let m1: String = rand::rng()
            .sample_iter(rand::distr::Alphanumeric)
            .take(16)
            .map(char::from)
            .collect();
        let m2: String = format!("{m1}_different");
        let k1 = derive_key(&m1);
        let k2 = derive_key(&m2);
        assert_ne!(k1, k2);
    }

    #[test]
    fn test_derive_key_empty_input() {
        let k1 = derive_key("");
        let k2 = derive_key("");
        assert_eq!(k1, k2);
        assert_eq!(k1.len(), 32);
    }

    #[test]
    fn test_derive_key_roundtrip() {
        let machine_id: String = rand::rng()
            .sample_iter(rand::distr::Alphanumeric)
            .take(16)
            .map(char::from)
            .collect();
        let key = derive_key(&machine_id);
        let plaintext = "derived key integration test";
        let encrypted = obfuscate_with_key(plaintext, &key);
        let decrypted = deobfuscate_with_key(&encrypted, &key);
        assert_eq!(decrypted, plaintext);
    }

    #[test]
    fn test_encrypt_with_derived_key_different_from_zero_key() {
        let machine_id = "test-machine-id";
        let derived = derive_key(machine_id);
        assert!(derived.iter().any(|&b| b != 0));
    }

    #[test]
    fn cleanup_metadata_cache_uses_filesystem_identity() {
        // `foo.yaml` and `FOO.yaml` are distinct files on a
        // case-sensitive volume: a key for the deleted one must go
        // even though a case variant survives. On a
        // case-insensitive volume the two spellings name one file,
        // so the same filesystem check keeps both keys.
        let unique = format!("zephyr_test_meta_cache_{}", std::process::id());
        let dir = std::env::temp_dir().join(&unique);
        std::fs::create_dir_all(&dir).unwrap();
        let case_sensitive = dir_is_case_sensitive(&dir);
        let paths = super::AppPaths {
            app_data_dir: dir.clone(),
            core_dir: dir.clone(),
            profiles_dir: dir.clone(),
        };
        std::fs::write(dir.join("FOO.yaml"), "port: 7890\n").unwrap();
        let mut metadata = super::ProfilesMetadata::default();
        // This test exercises file identity, so use metadata that does not
        // require the host's persistent encryption key.
        metadata.configs.insert(
            "foo.yaml".to_owned(),
            super::ConfigMetadata {
                last_updated: Some(1),
                ..Default::default()
            },
        );
        metadata.configs.insert(
            "FOO.yaml".to_owned(),
            super::ConfigMetadata {
                last_updated: Some(2),
                ..Default::default()
            },
        );
        super::save_metadata(&paths, &metadata).unwrap();
        super::cleanup_metadata_cache(&paths);
        let kept = super::load_metadata(&paths);
        if case_sensitive {
            assert!(!kept.configs.contains_key("foo.yaml"));
        } else {
            // Both spellings name the surviving file.
            assert!(kept.configs.contains_key("foo.yaml"));
        }
        assert!(kept.configs.contains_key("FOO.yaml"));

        // A directory carrying a YAML extension is not a profile:
        // its metadata must not survive the cleanup.
        std::fs::remove_file(dir.join("FOO.yaml")).unwrap();
        std::fs::create_dir(dir.join("FOO.yaml")).unwrap();
        super::save_metadata(&paths, &metadata).unwrap();
        super::cleanup_metadata_cache(&paths);
        let kept = super::load_metadata(&paths);
        assert!(!kept.configs.contains_key("FOO.yaml"));
        assert!(!kept.configs.contains_key("foo.yaml"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unreadable_primary_uses_only_a_valid_recovery_backup() {
        let directory = tempfile::tempdir().unwrap();
        let paths = super::AppPaths {
            app_data_dir: directory.path().to_path_buf(),
            core_dir: directory.path().to_path_buf(),
            profiles_dir: directory.path().to_path_buf(),
        };
        std::fs::create_dir(directory.path().join("metadata.json")).unwrap();
        let backup = directory.path().join("metadata.json.bak");
        let primary_error = super::read_metadata_raw(&paths).unwrap_err();
        std::fs::write(&backup, "invalid").unwrap();
        assert_eq!(super::read_metadata_raw(&paths).unwrap_err(), primary_error);
        std::fs::write(&backup, r#"{"configs":{"saved.yaml":{"url":"opaque"}}}"#).unwrap();
        let (raw, recovered) = super::read_metadata_raw(&paths).unwrap().unwrap();
        assert!(recovered);
        assert_eq!(raw["configs"]["saved.yaml"]["url"], "opaque");
    }

    #[test]
    fn private_network_opt_in_defaults_off_for_older_metadata() {
        // Records written before #284 have no field: they read as "off".
        let keyed: super::ConfigMetadata = serde_json::from_value(serde_json::json!({
            "url": "opaque", "sub_info": null, "user_agent": "ua"
        }))
        .unwrap();
        assert!(!keyed.allow_private_network);
        let positional: super::ConfigMetadata =
            serde_json::from_value(serde_json::json!(["opaque", null, 1, 3600, "ua"])).unwrap();
        assert!(!positional.allow_private_network);
        assert_eq!(positional.user_agent.as_deref(), Some("ua"));

        let on = super::ConfigMetadata {
            allow_private_network: true,
            ..Default::default()
        };
        let value = serde_json::to_value(&on).unwrap();
        assert_eq!(value["allow_private_network"], serde_json::json!(true));
        let back: super::ConfigMetadata = serde_json::from_value(value).unwrap();
        assert!(back.allow_private_network);
        // `false` is written too, so a merge over an older raw record clears it.
        let off = serde_json::to_value(super::ConfigMetadata::default()).unwrap();
        assert_eq!(off["allow_private_network"], serde_json::json!(false));
    }

    #[test]
    fn profile_kernel_override_round_trips_and_defaults_to_global() {
        let old: super::ConfigMetadata =
            serde_json::from_value(serde_json::json!({ "url": "opaque" })).unwrap();
        assert_eq!(old.kernel, None);
        let record = super::ConfigMetadata {
            kernel: Some(zephyr_kernel::KernelKind::SingBox),
            ..Default::default()
        };
        let value = serde_json::to_value(&record).unwrap();
        assert_eq!(value["kernel"], zephyr_kernel::KernelKind::SingBox.id());
        let decoded: super::ConfigMetadata = serde_json::from_value(value).unwrap();
        assert_eq!(decoded.kernel, Some(zephyr_kernel::KernelKind::SingBox));
    }

    #[test]
    fn fetch_as_defaults_to_auto_and_round_trips_explicit_modes() {
        let old: super::ConfigMetadata =
            serde_json::from_value(serde_json::json!({ "url": "opaque" })).unwrap();
        assert_eq!(old.fetch_as, super::FetchAs::Auto);

        for mode in [super::FetchAs::ClashOnly, super::FetchAs::ClashAndSingBox] {
            let record = super::ConfigMetadata {
                fetch_as: mode,
                ..Default::default()
            };
            let value = serde_json::to_value(&record).unwrap();
            let decoded: super::ConfigMetadata = serde_json::from_value(value).unwrap();
            assert_eq!(decoded.fetch_as, mode);
        }

        assert_eq!(
            serde_json::to_value(super::FetchAs::ClashAndSingBox).unwrap(),
            serde_json::json!("clashAndSingBox")
        );
    }

    #[test]
    fn raw_metadata_accepts_a_positional_root_without_losing_record_fields() {
        let directory = tempfile::tempdir().unwrap();
        let paths = super::AppPaths {
            app_data_dir: directory.path().to_path_buf(),
            core_dir: directory.path().to_path_buf(),
            profiles_dir: directory.path().to_path_buf(),
        };
        let original = serde_json::json!([{
            "sub.yaml": {"url": "opaque", "future": [1, 2]}
        }]);
        std::fs::write(directory.path().join("metadata.json"), original.to_string()).unwrap();
        let (raw, recovered) = super::read_metadata_raw(&paths).unwrap().unwrap();
        assert!(!recovered);
        assert_eq!(raw["configs"], original[0]);
    }

    #[test]
    fn backup_cleanup_preserves_surviving_raw_metadata() {
        let directory = tempfile::tempdir().unwrap();
        let paths = super::AppPaths {
            app_data_dir: directory.path().to_path_buf(),
            core_dir: directory.path().to_path_buf(),
            profiles_dir: directory.path().to_path_buf(),
        };
        std::fs::write(directory.path().join("keep.yaml"), "rules: []").unwrap();
        let backup = directory.path().join("metadata.json.bak");
        let original = serde_json::json!({
            "future": 7,
            "configs": {
                "gone.yaml": {},
                "keep.yaml": {"url": "opaque-unreadable", "future": [1, 2]}
            }
        });
        std::fs::write(&backup, original.to_string()).unwrap();
        super::cleanup_metadata_cache(&paths);
        let (saved, recovered) = super::read_metadata_raw(&paths).unwrap().unwrap();
        assert!(!recovered);
        assert_eq!(saved["future"], original["future"]);
        assert_eq!(
            saved["configs"]["keep.yaml"],
            original["configs"]["keep.yaml"]
        );
        assert!(saved["configs"].get("gone.yaml").is_none());
        assert!(!backup.exists());
    }

    #[test]
    fn metadata_save_retires_backup_only_after_publication() {
        let directory = tempfile::tempdir().unwrap();
        let paths = super::AppPaths {
            app_data_dir: directory.path().to_path_buf(),
            core_dir: directory.path().to_path_buf(),
            profiles_dir: directory.path().to_path_buf(),
        };
        let primary = directory.path().join("metadata.json");
        let backup = directory.path().join("metadata.json.bak");
        std::fs::write(&backup, "old backup").unwrap();
        std::fs::create_dir(&primary).unwrap();
        let metadata = super::ProfilesMetadata::default();
        assert!(super::save_metadata(&paths, &metadata).is_err());
        assert_eq!(std::fs::read_to_string(&backup).unwrap(), "old backup");
        std::fs::remove_dir(&primary).unwrap();
        super::save_metadata(&paths, &metadata).unwrap();
        assert!(!backup.exists());
    }

    #[test]
    fn key_names_existing_profile_rejects_paths_and_directory_links() {
        let unique = format!("zephyr_test_key_profile_{}", std::process::id());
        let dir = std::env::temp_dir().join(&unique);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("foo.yaml"), "port: 7890\n").unwrap();
        // A key carrying a path is not a managed profile, even when
        // the file it points at exists outside the directory.
        let outside_name = format!("zephyr_outside_{}.yaml", std::process::id());
        std::fs::write(dir.parent().unwrap().join(&outside_name), "port: 7891\n").unwrap();
        assert!(!super::key_names_existing_profile(
            &dir,
            &format!("../{outside_name}")
        ));
        assert!(!super::key_names_existing_profile(&dir, "sub/foo.yaml"));
        assert!(super::key_names_existing_profile(&dir, "foo.yaml"));
        assert!(!super::key_names_existing_profile(&dir, "run_config.yaml"));
        // A symlink to a directory is not a profile: the listing
        // hides it, so its metadata must not survive the cleanup.
        // A dangling symlink still counts: its target may return.
        // (Symlink creation needs privileges on Windows, so these
        // cases only run on unix.)
        #[cfg(unix)]
        {
            std::fs::create_dir(dir.join("realdir")).unwrap();
            std::os::unix::fs::symlink(dir.join("realdir"), dir.join("link.yaml")).unwrap();
            assert!(!super::key_names_existing_profile(&dir, "link.yaml"));
            std::os::unix::fs::symlink(dir.join("missing.yaml"), dir.join("dangling.yaml"))
                .unwrap();
            assert!(super::key_names_existing_profile(&dir, "dangling.yaml"));
            std::os::unix::fs::symlink(dir.join("foo.yaml"), dir.join("alias.yaml")).unwrap();
            assert!(super::key_names_existing_profile(&dir, "alias.yaml"));
        }

        let _ = std::fs::remove_file(dir.parent().unwrap().join(&outside_name));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn metadata_for_config_prefers_exact_key() {
        let unique = format!("zephyr_test_meta_lookup_{}", std::process::id());
        let dir = std::env::temp_dir().join(&unique);
        std::fs::create_dir_all(&dir).unwrap();
        let case_sensitive = dir_is_case_sensitive(&dir);
        std::fs::write(dir.join("FOO.yaml"), "port: 7890\n").unwrap();
        std::fs::write(dir.join("foo.yaml"), "port: 7891\n").unwrap();
        let mut metadata = super::ProfilesMetadata::default();
        metadata.configs.insert(
            "FOO.yaml".to_owned(),
            super::ConfigMetadata {
                url: Some("https://example.com/upper".to_owned()),
                ..Default::default()
            },
        );
        metadata.configs.insert(
            "foo.yaml".to_owned(),
            super::ConfigMetadata {
                url: Some("https://example.com/lower".to_owned()),
                ..Default::default()
            },
        );
        // Exact match wins when both spellings coexist as distinct
        // files. On a case-insensitive volume the two writes land on
        // one file, whose on-disk spelling is the first one written:
        // a lookup for the other spelling is a stale alias, so it
        // returns the on-disk record instead of the alias's own —
        // otherwise an overwrite under the alias spelling would
        // preserve the alias's stale URL and delete the current
        // record. (Only exercisable on a case-insensitive volume;
        // on Linux the two spellings are distinct files and the
        // exact-key branch is what runs.)
        let found = super::metadata_for_config(&metadata, &dir, "FOO.yaml").unwrap();
        assert_eq!(found.url.as_deref(), Some("https://example.com/upper"));
        let found = super::metadata_for_config(&metadata, &dir, "foo.yaml").unwrap();
        if case_sensitive {
            assert_eq!(found.url.as_deref(), Some("https://example.com/lower"));
        } else {
            assert_eq!(found.url.as_deref(), Some("https://example.com/upper"));
        }
        assert!(super::metadata_for_config(&metadata, &dir, "bar.yaml").is_none());

        // A case-variant key alone does not match on a
        // case-sensitive volume: the key names a different (missing)
        // file, so the fallback must not conflate it. On a
        // case-insensitive volume both spellings name the same file,
        // so the variant key is the file's record.
        let mut metadata = super::ProfilesMetadata::default();
        metadata.configs.insert(
            "foo.yaml".to_owned(),
            super::ConfigMetadata {
                url: Some("https://example.com/lower".to_owned()),
                ..Default::default()
            },
        );
        if case_sensitive {
            assert!(super::metadata_for_config(&metadata, &dir, "FOO.yaml").is_none());
        } else {
            let found = super::metadata_for_config(&metadata, &dir, "FOO.yaml").unwrap();
            assert_eq!(found.url.as_deref(), Some("https://example.com/lower"));
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn decrypt_all_profiles_refuses_failed_imported_profiles() {
        use std::collections::HashSet;
        use std::path::PathBuf;
        let unique = format!("zephyr_test_decrypt_refused_{}", std::process::id());
        let dir = std::env::temp_dir().join(&unique);
        std::fs::create_dir_all(&dir).unwrap();

        // Unreadable content: invalid UTF-8, so the read itself fails.
        let bad_read = dir.join("imported-bad-read.yaml");
        std::fs::write(&bad_read, [0xFF, 0xFE]).unwrap();
        // Encrypted-looking but undecryptable: base64 of "v2:" only,
        // too short for a nonce + ciphertext.
        let bad_decrypt = dir.join("imported-bad-decrypt.yaml");
        std::fs::write(&bad_decrypt, "djI6").unwrap();
        // A valid encrypted profile: decrypts and is written plaintext.
        let good = dir.join("imported-good.yaml");
        let key = random_test_key();
        let encrypted = obfuscate_with_key("port: 7890\n", &key);
        std::fs::write(&good, &encrypted).unwrap();
        // The same undecryptable content, but pre-existing: it stays
        // encrypted and must never be refused.
        let preexisting = dir.join("preexisting-bad-decrypt.yaml");
        std::fs::write(&preexisting, "djI6").unwrap();

        let imported: HashSet<PathBuf> = [bad_read.clone(), bad_decrypt.clone(), good.clone()]
            .into_iter()
            .collect();
        let (result, refused) = super::decrypt_all_profiles_with(&dir, Some(&imported), |value| {
            try_deobfuscate_with_key(value, &key)
        });
        assert!(result.is_err());
        let refused_set: HashSet<PathBuf> = refused.into_iter().collect();
        assert_eq!(refused_set.len(), 2);
        assert!(refused_set.contains(&bad_read));
        assert!(refused_set.contains(&bad_decrypt));
        assert!(!refused_set.contains(&preexisting));
        assert!(!refused_set.contains(&good));
        // The good profile decrypted; the pre-existing bad one is
        // untouched and still encrypted on disk.
        let good_content = std::fs::read_to_string(&good).unwrap();
        assert!(!super::is_encrypted_content(&good_content));
        assert!(good_content.contains("7890"));
        assert_eq!(std::fs::read_to_string(&preexisting).unwrap(), "djI6");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    #[cfg(unix)]
    fn decrypt_all_profiles_refuses_write_failure() {
        use std::os::unix::fs::PermissionsExt as _;
        let unique = format!("zephyr_test_decrypt_write_{}", std::process::id());
        let dir = std::env::temp_dir().join(&unique);
        std::fs::create_dir_all(&dir).unwrap();
        let good = dir.join("imported-good.yaml");
        let key = random_test_key();
        let encrypted = obfuscate_with_key("port: 7890\n", &key);
        std::fs::write(&good, &encrypted).unwrap();
        // A read-only profiles dir blocks the atomic write (its temp
        // file cannot be created): the encrypted original stays on
        // disk and must be refused, or it would decrypt onto disk
        // as-is the next time encryption is off.
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555)).unwrap();
        // Root ignores the read-only bits: if a probe write still
        // succeeds, permissions are not enforced here and the failure
        // cannot be observed — skip rather than assert a false negative.
        let probe = dir.join(".probe");
        if std::fs::write(&probe, b"").is_ok() {
            let _ = std::fs::remove_file(&probe);
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
            let _ = std::fs::remove_dir_all(&dir);
            return;
        }
        let imported: std::collections::HashSet<std::path::PathBuf> =
            std::iter::once(good.clone()).collect();
        let (result, refused) = super::decrypt_all_profiles_with(&dir, Some(&imported), |value| {
            try_deobfuscate_with_key(value, &key)
        });
        assert!(result.is_err());
        assert_eq!(refused, vec![good.clone()]);
        assert!(super::is_encrypted_content(
            &std::fs::read_to_string(&good).unwrap()
        ));
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn plaintext_starting_with_ciphertext_prefix_is_not_encrypted() {
        assert!(super::is_encrypted_content("djI6AAAA+/=="));
        assert!(super::is_encrypted_content("djI6AAAA\n"));
        assert!(!super::is_encrypted_content("djI6: value\nport: 7890\n"));
        assert!(!super::is_encrypted_content("djI6abc:\n  - x\n"));
        assert!(!super::is_encrypted_content("port: 7890\n"));
    }

    #[test]
    #[cfg(unix)]
    fn metadata_key_for_config_symlink_case_variant() {
        let unique = format!("zephyr_test_meta_symlink_{}", std::process::id());
        let dir = std::env::temp_dir().join(&unique);
        std::fs::create_dir_all(&dir).unwrap();
        let case_sensitive = dir_is_case_sensitive(&dir);
        std::fs::write(dir.join("target.yaml"), "port: 7890\n").unwrap();
        std::os::unix::fs::symlink(dir.join("target.yaml"), dir.join("alias.yaml")).unwrap();
        let mut metadata = super::ProfilesMetadata::default();
        metadata.configs.insert(
            "alias.yaml".to_owned(),
            super::ConfigMetadata {
                url: Some("https://example.com/alias".to_owned()),
                ..Default::default()
            },
        );
        metadata.configs.insert(
            "target.yaml".to_owned(),
            super::ConfigMetadata {
                url: Some("https://example.com/target".to_owned()),
                ..Default::default()
            },
        );
        // The alias keeps its own record: the lookup must not claim
        // the target's metadata for it.
        let found = super::metadata_for_config(&metadata, &dir, "alias.yaml").unwrap();
        assert_eq!(found.url.as_deref(), Some("https://example.com/alias"));
        let found = super::metadata_for_config(&metadata, &dir, "target.yaml").unwrap();
        assert_eq!(found.url.as_deref(), Some("https://example.com/target"));
        // A differently-cased request for the symlink resolves to the
        // alias's record on a case-insensitive volume, where the
        // spelling names the same link. On a case-sensitive volume
        // the spelling names no file at all, so there is nothing to
        // resolve.
        if case_sensitive {
            assert!(super::metadata_for_config(&metadata, &dir, "ALIAS.YAML").is_none());
        } else {
            let found = super::metadata_for_config(&metadata, &dir, "ALIAS.YAML").unwrap();
            assert_eq!(found.url.as_deref(), Some("https://example.com/alias"));
        }

        let _ = std::fs::remove_dir_all(&dir);
    }
}
