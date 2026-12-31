use super::core_process::{open_log_file_for_append, resolve_safe_logs_subdir};
use std::fs::{self, File};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

/// Manages writing to a daily-rotated log file with size limits.
pub struct LogWriter {
    app_data: PathBuf,
    max_file_bytes: AtomicU64,
    current_file: Mutex<Option<CurrentFile>>,
}

struct CurrentFile {
    file: File,
    date: String,
    written_bytes: u64,
}

impl LogWriter {
    #[must_use]
    pub const fn new(app_data: PathBuf, max_file_mb: u32) -> Self {
        Self {
            app_data,
            max_file_bytes: AtomicU64::new(max_file_mb as u64 * 1024 * 1024),
            current_file: Mutex::new(None),
        }
    }

    /// Set the max file size dynamically.
    pub fn set_max_file_mb(&self, max_file_mb: u32) {
        self.max_file_bytes
            .store(max_file_mb as u64 * 1024 * 1024, Ordering::Relaxed);
    }

    /// Append a line to today's log file.
    /// Rotates to a new file if date changed or size exceeded.
    pub(crate) fn write_event(
        &self,
        event: &crate::backend_event::BackendEvent,
    ) -> Result<(), String> {
        let line = event.log_line();
        let today = today_string();
        let mut guard = self
            .current_file
            .lock()
            .map_err(|e| format!("LogWriter lock poisoned: {e}"))?;

        let max_bytes = self.max_file_bytes.load(Ordering::Relaxed);
        let needs_new_file = match guard.as_ref() {
            None => true,
            Some(cf) => cf.date != today || cf.written_bytes >= max_bytes,
        };

        if needs_new_file {
            let (file, initial_bytes) = self.open_new_file(&today)?;
            *guard = Some(CurrentFile {
                file,
                date: today,
                written_bytes: initial_bytes,
            });
        }

        if let Some(cf) = guard.as_mut() {
            let bytes = line.len() as u64 + 1; // +1 for newline
            if let Err(e) = writeln!(cf.file, "{line}") {
                return Err(format!("Failed to write log line: {e}"));
            }
            cf.written_bytes += bytes;
        }

        drop(guard);
        Ok(())
    }

    /// Recheck both directory components on each rotation. A previously
    /// opened file stays on its own handle until then.
    fn open_new_file(&self, date: &str) -> Result<(File, u64), String> {
        let dir = resolve_safe_logs_subdir(&self.app_data, &["logs", "app"], true)
            .ok_or("Cannot safely open the application log directory")?;
        let max_bytes = self.max_file_bytes.load(Ordering::Relaxed);
        for seq in 1..100 {
            let path = if seq == 1 {
                dir.join(format!("{date}.log"))
            } else {
                dir.join(format!("{date}-{seq}.log"))
            };
            let file =
                open_log_file_for_append(&path).map_err(|_error| "Cannot open application log")?;
            let len = file
                .metadata()
                .map_err(|_error| "Cannot inspect application log")?
                .len();
            if len < max_bytes {
                return Ok((file, len));
            }
        }
        Err("Too many log file sequences for one day".to_owned())
    }
}

/// Get today's date string in YYYY-MM-DD format.
fn today_string() -> String {
    chrono::Local::now().format("%Y-%m-%d").to_string()
}

#[derive(Clone, Copy)]
pub(crate) enum LogSource {
    App,
    Core,
}

/// Resolve at cleanup time, after the worker has started. Only daily logs
/// owned by the two writers qualify for retention cleanup.
pub(crate) fn cleanup_old_logs(base: &Path, source: LogSource, retention_days: u32) {
    if retention_days == 0 {
        return;
    }
    let name = match source {
        LogSource::App => "app",
        LogSource::Core => "core",
    };
    let Some(dir) = resolve_safe_logs_subdir(base, &["logs", name], false) else {
        return;
    };
    let Some(cutoff) = std::time::SystemTime::now().checked_sub(std::time::Duration::from_secs(
        u64::from(retention_days) * 86400,
    )) else {
        return;
    };
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if super::log_export::log_date(&path).is_none() {
            continue;
        }
        let Ok(meta) = entry.metadata() else { continue };
        if meta.is_file() && meta.modified().is_ok_and(|time| time < cutoff) {
            let _ = fs::remove_file(&path);
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::backend_event::{codes, BackendEvent, BackendModule};
    use std::{io, os::unix::fs::symlink, time::SystemTime};

    #[test]
    fn redirected_rotation_and_cleanup_never_touch_another_directory() -> io::Result<()> {
        let home = tempfile::tempdir()?;
        let other = tempfile::tempdir()?;
        let day = format!("{}.log", today_string());
        let original = other.path().join(&day);
        fs::write(&original, "private")?;
        File::options()
            .write(true)
            .open(&original)?
            .set_modified(SystemTime::UNIX_EPOCH)?;
        let app = home.path().join("logs/app");
        fs::create_dir(home.path().join("logs"))?;
        symlink(other.path(), &app)?;
        let writer = LogWriter::new(home.path().to_owned(), 1);
        let event = BackendEvent::warn(BackendModule::Core, codes::CORE_CACHE_LOCKED, "secret");
        assert!(writer.write_event(&event).is_err());
        cleanup_old_logs(home.path(), LogSource::App, 1);
        fs::remove_file(&app)?;
        fs::create_dir(&app)?;
        let file = app.join(&day);
        for link in [symlink::<&PathBuf, &PathBuf>, fs::hard_link] {
            link(&original, &file)?;
            assert!(writer.write_event(&event).is_err());
            assert!(super::super::core_process::open_log_file_for_read(&file).is_err());
            fs::remove_file(&file)?;
        }
        writer.write_event(&event).map_err(io::Error::other)?;
        assert_eq!(fs::read_to_string(original)?, "private");
        let saved = fs::read_to_string(file)?;
        assert!(saved.contains("(#1005)") && !saved.contains("secret"));
        Ok(())
    }
}
