//! Official notices.
//!
//! The project can publish a short signed JSON document of notices in a
//! GitHub gist owned by the maintainer. This module fetches it with the
//! same direct-first HTTP clients the updater uses, verifies it with the
//! release signing key, refuses a replayed older copy, and hands it to the
//! page, which picks the entries that apply to this install. The page skips
//! the fetch when official notices are turned off in Settings (see
//! `PRIVACY.md`).

use serde::Serialize;
use tauri::command;

/// The published notices document.
const NOTICES_URL: &str =
    "https://gist.githubusercontent.com/Juwan-Hwang/0e1c5d1a3af4d2f9c60bc2c9943e34c5/raw/notices.json";
/// Its minisign signature, made with the release signing key.
const NOTICES_SIGNATURE_URL: &str =
    "https://gist.githubusercontent.com/Juwan-Hwang/0e1c5d1a3af4d2f9c60bc2c9943e34c5/raw/notices.json.minisig";
/// Upper bound for the notices document; real ones are a few kilobytes.
const NOTICES_MAX_BYTES: usize = 256 * 1024;
/// Upper bound for its signature; a minisign signature is a few hundred bytes.
const NOTICES_SIGNATURE_MAX_BYTES: usize = 4 * 1024;
/// File in the app data directory holding the newest `issued_at` accepted so
/// far, so an older (replayed) signed document is refused.
const NOTICES_SEEN_FILE: &str = "notices-issued-at";

/// Serializes the read-compare-write of [`NOTICES_SEEN_FILE`].
static NOTICES_SEEN_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// A verified notices document and what the page needs to pick the
/// entries that apply here.
#[derive(Debug, Serialize)]
pub struct NoticesPayload {
    /// The signed document, unchanged.
    pub document: String,
    /// Built by the upstream release workflow (`ZEPHYR_OFFICIAL_BUILD=1`).
    pub official_build: bool,
    /// `installer`, `portable` or `flatpak`.
    pub install: &'static str,
    /// `windows`, `macos` or `linux`.
    pub platform: &'static str,
}

/// Whether a `ZEPHYR_OFFICIAL_BUILD` value marks an upstream CI build.
#[must_use]
fn is_official_build_flag(value: Option<&str>) -> bool {
    value == Some("1")
}

/// Whether this binary came from the upstream release workflow. It only tells
/// a CI-built package from one built elsewhere; it proves nothing about a copy
/// built from the same workflow.
#[must_use]
fn official_build() -> bool {
    is_official_build_flag(option_env!("ZEPHYR_OFFICIAL_BUILD"))
}

/// How this copy is installed. Flatpak wins over a portable marker, which
/// a sandboxed build cannot meaningfully have.
#[must_use]
const fn install_kind(flatpak: bool, portable: bool) -> &'static str {
    if flatpak {
        "flatpak"
    } else if portable {
        "portable"
    } else {
        "installer"
    }
}

/// The platform name notices target.
#[must_use]
const fn notice_platform() -> &'static str {
    if cfg!(target_os = "windows") {
        "windows"
    } else if cfg!(target_os = "macos") {
        "macos"
    } else {
        "linux"
    }
}

/// The document's `issued_at`, an RFC 3339 timestamp.
fn notices_issued_at(document: &str) -> Result<chrono::DateTime<chrono::Utc>, String> {
    let value: serde_json::Value =
        serde_json::from_str(document).map_err(|e| format!("Invalid notices document: {e}"))?;
    let issued = value
        .get("issued_at")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| "Notices document has no issued_at".to_owned())?;
    chrono::DateTime::parse_from_rfc3339(issued)
        .map(|time| time.with_timezone(&chrono::Utc))
        .map_err(|e| format!("Invalid notices issued_at: {e}"))
}

/// Refuse a document older than the newest one accepted before. The same
/// document fetched again (equal time) is fine.
fn check_notices_fresh(
    issued: chrono::DateTime<chrono::Utc>,
    seen: Option<chrono::DateTime<chrono::Utc>>,
) -> Result<(), String> {
    match seen {
        Some(newest) if issued < newest => Err(format!(
            "Notices document is older than one already seen ({issued} < {newest})"
        )),
        _ => Ok(()),
    }
}

/// Read the newest accepted `issued_at`; a missing or unreadable file is none.
fn read_notices_seen(path: &std::path::Path) -> Option<chrono::DateTime<chrono::Utc>> {
    let text = std::fs::read_to_string(path).ok()?;
    chrono::DateTime::parse_from_rfc3339(text.trim())
        .ok()
        .map(|time| time.with_timezone(&chrono::Utc))
}

/// Accept `issued` if it is not older than the newest seen, and record it.
fn accept_notices_issued_at(
    path: &std::path::Path,
    issued: chrono::DateTime<chrono::Utc>,
) -> Result<(), String> {
    let _guard = NOTICES_SEEN_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let seen = read_notices_seen(path);
    check_notices_fresh(issued, seen)?;
    if seen != Some(issued) {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        }
        let tmp = path.with_extension("tmp");
        std::fs::write(&tmp, issued.to_rfc3339()).map_err(|e| e.to_string())?;
        std::fs::rename(&tmp, path).map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// Fetch the notices document and its signature, verify both, and
/// refuse a replayed older document. Nothing unverified reaches the page.
#[command]
pub async fn fetch_notices(app: tauri::AppHandle) -> Result<NoticesPayload, String> {
    let client = crate::updater::build_metadata_client(Some(&app)).await?;
    let (document_res, signature_res) = tokio::join!(
        client.get_text_capped(NOTICES_URL, NOTICES_MAX_BYTES),
        client.get_text_capped(NOTICES_SIGNATURE_URL, NOTICES_SIGNATURE_MAX_BYTES),
    );
    let document = document_res.map_err(|e| format!("Failed to fetch notices: {e}"))?;
    let signature = signature_res.map_err(|e| format!("Failed to fetch notices signature: {e}"))?;
    crate::minisign_verify::verify_minisign_bytes(document.as_bytes(), &signature)?;
    let issued = notices_issued_at(&document)?;
    let seen_path = crate::core_manager::core::core_process::resolve_app_paths(&app)?
        .app_data_dir
        .join(NOTICES_SEEN_FILE);
    let accept = tokio::task::spawn_blocking(move || accept_notices_issued_at(&seen_path, issued));
    accept.await.map_err(|e| e.to_string())??;
    Ok(NoticesPayload {
        document,
        official_build: official_build(),
        install: install_kind(
            crate::core_manager::core::core_process::is_flatpak(),
            crate::core_manager::core::core_process::is_portable_mode(),
        ),
        platform: notice_platform(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn utc(text: &str) -> chrono::DateTime<chrono::Utc> {
        chrono::DateTime::parse_from_rfc3339(text)
            .unwrap()
            .with_timezone(&chrono::Utc)
    }

    #[test]
    fn notices_official_flag_is_exactly_one() {
        assert!(is_official_build_flag(Some("1")));
        assert!(!is_official_build_flag(Some("")));
        assert!(!is_official_build_flag(Some("true")));
        assert!(!is_official_build_flag(None));
    }

    #[test]
    fn notices_install_kind() {
        assert_eq!(install_kind(false, false), "installer");
        assert_eq!(install_kind(false, true), "portable");
        assert_eq!(install_kind(true, false), "flatpak");
        assert_eq!(install_kind(true, true), "flatpak");
    }

    #[test]
    fn notices_platform_is_a_known_name() {
        assert!(["windows", "macos", "linux"].contains(&notice_platform()));
    }

    #[test]
    fn notices_issued_at_is_read_from_the_document() {
        let doc = r#"{"schema":1,"issued_at":"2026-12-31T08:00:00+08:00","notices":[]}"#;
        assert_eq!(notices_issued_at(doc).unwrap(), utc("2026-12-31T00:00:00Z"));
        assert!(notices_issued_at(r#"{"schema":1}"#).is_err());
        assert!(notices_issued_at(r#"{"issued_at":"yesterday"}"#).is_err());
        assert!(notices_issued_at("not json").is_err());
    }

    #[test]
    fn notices_older_document_is_refused() {
        let newer = utc("2026-12-31T00:00:00Z");
        let older = utc("2026-12-30T00:00:00Z");
        assert!(check_notices_fresh(older, None).is_ok());
        assert!(check_notices_fresh(newer, Some(older)).is_ok());
        assert!(check_notices_fresh(newer, Some(newer)).is_ok());
        assert!(check_notices_fresh(older, Some(newer)).is_err());
    }

    #[test]
    fn notices_seen_time_is_recorded_and_enforced() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join(NOTICES_SEEN_FILE);
        let first = utc("2026-12-30T00:00:00Z");
        let second = utc("2026-12-31T00:00:00Z");
        accept_notices_issued_at(&path, first).unwrap();
        assert_eq!(read_notices_seen(&path), Some(first));
        accept_notices_issued_at(&path, second).unwrap();
        assert_eq!(read_notices_seen(&path), Some(second));
        // A replay of the older signed document is refused and changes nothing.
        assert!(accept_notices_issued_at(&path, first).is_err());
        assert_eq!(read_notices_seen(&path), Some(second));
        // The same document again is fine.
        accept_notices_issued_at(&path, second).unwrap();
    }

    #[test]
    fn notices_unreadable_seen_file_counts_as_none() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(NOTICES_SEEN_FILE);
        assert_eq!(read_notices_seen(&path), None);
        std::fs::write(&path, "garbage").unwrap();
        assert_eq!(read_notices_seen(&path), None);
    }
}
