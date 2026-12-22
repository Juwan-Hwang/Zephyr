//! The service's own log (`%ProgramData%\Zephyr\service\logs\service.log`).

use std::io::Write as _;

/// The log is moved to `service.log.old` once it grows past this.
const MAX_LOG_BYTES: u64 = 1024 * 1024;

/// Append a line, best effort. Only into the log directory the installer
/// created: a missing directory, or one that is a link, is never written
/// through (before installation `%ProgramData%\Zephyr` may hold anything).
pub fn write(message: &str) {
    let layout = super::layout();
    let dir = layout.logs_dir();
    let is_plain_dir = std::fs::symlink_metadata(&dir)
        .is_ok_and(|meta| meta.is_dir() && !meta.file_type().is_symlink());
    if !is_plain_dir {
        return;
    }
    let path = layout.service_log();
    if std::fs::metadata(&path).is_ok_and(|meta| meta.len() > MAX_LOG_BYTES) {
        let _ = std::fs::rename(&path, path.with_extension("log.old"));
    }
    let seconds = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs());
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    {
        let _ = writeln!(file, "[{seconds}] {message}");
    }
}
