use tauri::State;

use super::{CoreState, ReadLogResult};

/// Keep one bounded prefix per physical record. Offsets count the original
/// bytes, including invalid UTF-8 and any discarded suffix. Both the local
/// viewer and aggregate export limit readers to a snapshot of the file size.
pub(super) fn read_record(
    reader: &mut impl std::io::BufRead,
    buf: &mut Vec<u8>,
) -> std::io::Result<u64> {
    use std::io::{BufRead as _, Read as _};
    const LIMIT: u64 = 16 * 1024;
    buf.clear();
    let count = reader.by_ref().take(LIMIT).read_until(b'\n', buf)? as u64;
    if count == LIMIT && !buf.ends_with(b"\n") {
        return Ok(count + reader.skip_until(b'\n')? as u64);
    }
    Ok(count)
}

fn local_line(buf: &[u8]) -> String {
    let raw = String::from_utf8_lossy(buf);
    let event = zephyr_kernel::exit::OutputEvent::from_log(&raw);
    let time = raw
        .strip_prefix("time=\"")
        .and_then(|rest| rest.split_once('"'))
        .and_then(|(value, _)| chrono::DateTime::parse_from_rfc3339(value).ok())
        .map(|date| date.to_utc().to_rfc3339())
        .unwrap_or_default();
    format!(
        "time=\"{time}\" level={} msg=\"{}\"\n",
        event.level(),
        event.code()
    )
}

/// Read lines from a log file starting at `start_offset`, up to `max_lines`.
///
/// This is the pure-logic core of `read_core_log`, extracted for testability.
/// Returns `ReadLogResult` with the read lines, next byte offset, and rotation flag.
fn read_log_file(
    path: &std::path::Path,
    start_offset: u64,
    max_lines: usize,
) -> Result<ReadLogResult, String> {
    let file = super::core_process::open_log_file_for_read(path)
        .map_err(|e| format!("Failed to open log file: {e}"))?;

    let metadata = file
        .metadata()
        .map_err(|e| format!("Failed to read log metadata: {e}"))?;
    let file_size = metadata.len();

    // Detect log rotation: if the requested offset exceeds the current file size,
    // the file was likely rotated. Signal the frontend to reset.
    let rotated = start_offset > file_size;

    use std::io::{Read as _, Seek as _, SeekFrom};
    let mut reader = std::io::BufReader::new(file);

    if start_offset > 0 && !rotated {
        reader
            .seek(SeekFrom::Start(start_offset))
            .map_err(|e| e.to_string())?;
    }

    let capped_max_lines = max_lines.min(2000);
    let mut lines = Vec::with_capacity(capped_max_lines);
    let mut bytes_read = if rotated { 0 } else { start_offset };

    let mut snapshot = reader.take(file_size - bytes_read);
    let mut buf = Vec::new();
    for _ in 0..capped_max_lines {
        let count = read_record(&mut snapshot, &mut buf).map_err(|e| e.to_string())?;
        if count == 0 {
            break;
        }
        bytes_read += count;
        lines.push(local_line(&buf));
    }

    Ok(ReadLogResult {
        lines,
        next_offset: bytes_read,
        file_size,
        has_more: bytes_read < file_size,
        rotated,
    })
}

const fn resolve_core_log_path_for_read(
    last_log_path: Option<&str>,
    core_started: bool,
) -> Result<&str, &'static str> {
    match last_log_path {
        Some(path) => Ok(path),
        None if core_started => Err("Core is running, but the core log file could not be opened"),
        None => Err("No log file available (core not started)"),
    }
}

#[tauri::command]
#[allow(clippy::needless_pass_by_value)]
pub fn read_core_log(
    state: State<'_, CoreState>,
    offset: Option<u64>,
    limit: Option<usize>,
) -> Result<ReadLogResult, String> {
    let lock = state.0.lock().map_err(|e| e.to_string())?;
    let log_path_owned =
        resolve_core_log_path_for_read(lock.last_log_path(), lock.started_at().is_some())
            .map(str::to_owned)
            .map_err(str::to_owned)?;
    drop(lock);

    read_log_file(
        std::path::Path::new(&log_path_owned),
        offset.unwrap_or(0),
        limit.unwrap_or(500),
    )
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]
mod tests {
    use super::*;
    use std::io::Write as _;

    #[test]
    fn history_projects_each_record_before_returning_to_the_webview() {
        let mut file = create_temp_log_file(
            "time=\"2026-12-26T05:02:00+02:00\" level=error msg=\"CACHE_BUSY\"\r\n\
             time=\"token\" level=warning msg=\"[TCP] https://secret.invalid\"\n",
        );
        file.write_all(b"\xfftoken=secret").unwrap();
        let page = read_log_file(file.path(), 0, 10).unwrap();
        assert_eq!(
            page.lines,
            [
                "time=\"2026-12-26T03:02:00+00:00\" level=error msg=\"CACHE_BUSY\"\n",
                "time=\"\" level=warning msg=\"TCP\"\n",
                "time=\"\" level=info msg=\"KERNEL_OUTPUT\"\n",
            ]
        );
        assert_eq!(page.next_offset, page.file_size);
    }

    #[cfg(unix)]
    #[test]
    fn history_rejects_redirected_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("log");
        let file = create_temp_log_file("secret");
        std::os::unix::fs::symlink(file.path(), &path).unwrap();
        assert!(read_log_file(&path, 0, 1).is_err());
    }

    #[test]
    fn test_offset_inside_multibyte_char() {
        let file = create_temp_log_file("节点一\nERROR [DNS] secret\n");
        // Byte 1 is inside the first three-byte character.
        let result = read_log_file(file.path(), 1, 10).unwrap();
        assert_eq!(result.lines.len(), 2);
        assert_eq!(result.lines[1], "time=\"\" level=error msg=\"DNS\"\n");
    }

    fn create_temp_log_file(content: &str) -> tempfile::NamedTempFile {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        write!(file, "{content}").unwrap();
        file
    }

    #[test]
    fn test_read_log_from_start() {
        let file = create_temp_log_file("[TCP]\n[UDP]\n[DNS]\n");
        let result = read_log_file(file.path(), 0, 100).unwrap();
        assert_eq!(result.lines.len(), 3);
        assert_eq!(result.lines[0], "time=\"\" level=info msg=\"TCP\"\n");
        assert_eq!(result.lines[1], "time=\"\" level=info msg=\"UDP\"\n");
        assert_eq!(result.lines[2], "time=\"\" level=info msg=\"DNS\"\n");
        assert!(!result.has_more);
        assert!(!result.rotated);
    }

    #[test]
    fn test_read_log_with_offset() {
        let file = create_temp_log_file("[TCP]\n[UDP]\n[DNS]\n");
        let result = read_log_file(file.path(), 6, 100).unwrap();
        assert_eq!(result.lines.len(), 2);
        assert_eq!(result.lines[0], "time=\"\" level=info msg=\"UDP\"\n");
        assert_eq!(result.lines[1], "time=\"\" level=info msg=\"DNS\"\n");
    }

    #[test]
    fn test_read_log_limit_lines() {
        let file = create_temp_log_file("a\nb\nc\nd\ne\n");
        let result = read_log_file(file.path(), 0, 2).unwrap();
        assert_eq!(result.lines.len(), 2);
        assert_eq!(result.next_offset, 4);
        assert_eq!(result.lines, [local_line(b""), local_line(b"")]);
        assert!(result.has_more);
    }

    #[test]
    fn test_read_log_rotation_detected() {
        let file = create_temp_log_file("short\n");
        let file_size = file.path().metadata().unwrap().len();
        let result = read_log_file(file.path(), file_size + 1000, 100).unwrap();
        assert!(result.rotated);
        assert_eq!(result.lines.len(), 1);
    }

    #[test]
    fn test_read_log_empty_file() {
        let file = create_temp_log_file("");
        let result = read_log_file(file.path(), 0, 100).unwrap();
        assert_eq!(result.lines.len(), 0);
        assert!(!result.has_more);
        assert_eq!(result.next_offset, 0);
    }

    #[test]
    fn test_read_log_nonexistent_file() {
        let result = read_log_file(std::path::Path::new("/nonexistent/path/log.txt"), 0, 100);
        assert!(result.is_err());
    }

    #[test]
    fn test_read_log_next_offset_advances() {
        let file = create_temp_log_file("hello\nworld\n");
        let result = read_log_file(file.path(), 0, 100).unwrap();
        assert_eq!(result.next_offset, result.file_size);
    }

    #[test]
    fn test_read_log_max_lines_capped_at_2000() {
        let content: String = (0..3000)
            .map(|i| format!("line{i}\n"))
            .collect::<Vec<_>>()
            .join("");
        let file = create_temp_log_file(&content);
        let result = read_log_file(file.path(), 0, 5000).unwrap();
        assert_eq!(result.lines.len(), 2000);
        assert!(result.has_more);
    }

    #[test]
    fn test_open_log_file_for_append_allows_concurrent_reads_and_blocks_windows_delete() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("zephyr-mihomo-test.log");

        let mut writer = super::super::core_process::open_log_file_for_append(&path).unwrap();
        writeln!(writer, "level=info msg=\"core started\"").unwrap();
        writer.flush().unwrap();

        // Concurrent reader must succeed while the writer holds the append handle.
        let read_res = read_log_file(&path, 0, 100).unwrap();
        assert_eq!(read_res.lines.len(), 1);
        assert_eq!(read_res.lines[0], local_line(b""));

        // On Windows, omitting FILE_SHARE_DELETE prevents Storage Sense / external
        // cleaners from unlinking the active core log while mihomo is writing.
        #[cfg(target_os = "windows")]
        {
            assert!(
                std::fs::remove_file(&path).is_err(),
                "active Windows core log handle must block external deletion"
            );
        }

        drop(writer);
        std::fs::remove_file(&path).unwrap();
    }

    fn find_dead_pid() -> u32 {
        use super::super::core_process::is_pid_alive;
        // Start from a high PID well above typical OS process tables and verify
        // it is not alive so the test is deterministic across environments.
        let mut candidate = 2_000_000_000u32;
        while is_pid_alive(candidate) {
            candidate = candidate.saturating_sub(1);
        }
        candidate
    }

    #[test]
    fn service_diagnostic_logs_are_pruned_in_both_directories_and_guard_live_owners() {
        use super::super::core_process::{
            cleanup_stale_runtime_core_logs_with_fallback, is_pid_alive,
            open_core_log_for_start_with_fallback, parse_runtime_log_pid, runtime_core_logs_dir,
        };
        assert_eq!(
            parse_runtime_log_pid("zephyr-mihomo-12-34-service.log"),
            None
        );
        assert_eq!(
            parse_runtime_log_pid("zephyr-mihomo-12-34-1-other.log"),
            None
        );
        assert_eq!(
            parse_runtime_log_pid("zephyr-mihomo-12-34-1-service.log"),
            Some(12)
        );
        for fallback in [false, true] {
            let app = tempfile::tempdir().unwrap();
            let temp = tempfile::tempdir().unwrap();
            let runtime = runtime_core_logs_dir(app.path());
            let dir = if fallback {
                std::fs::create_dir_all(runtime.parent().unwrap()).unwrap();
                std::fs::write(&runtime, "block").unwrap();
                temp.path()
            } else {
                std::fs::create_dir_all(&runtime).unwrap();
                runtime.as_path()
            };
            let live = (1..=65_536)
                .find(|pid| *pid != std::process::id() && is_pid_alive(*pid))
                .unwrap();
            let sibling = dir.join(format!("zephyr-mihomo-{live}-1-1-service.log"));
            std::fs::write(&sibling, "live").unwrap();
            for _ in 0..10 {
                drop(
                    open_core_log_for_start_with_fallback(
                        app.path(),
                        temp.path(),
                        "service",
                        false,
                    )
                    .unwrap(),
                );
            }
            assert_eq!(std::fs::read_dir(dir).unwrap().count(), 6);
            let stale = dir.join(format!("zephyr-mihomo-{}-1-1-service.log", find_dead_pid()));
            std::fs::write(&stale, "stale").unwrap();
            cleanup_stale_runtime_core_logs_with_fallback(app.path(), temp.path());
            assert!(!stale.exists());
            assert!(sibling.exists());
            assert_eq!(std::fs::read_dir(dir).unwrap().count(), 6);
        }
    }

    #[test]
    fn test_ephemeral_core_log_uses_runtime_dir_and_cleans_stale_sessions() {
        use super::super::core_process::{
            cleanup_stale_runtime_core_logs_with_fallback, open_core_log_for_start_with_fallback,
            parse_runtime_log_pid, runtime_core_logs_dir,
        };

        assert_eq!(
            parse_runtime_log_pid("zephyr-mihomo-12345-1700000-0-run.log"),
            Some(12345)
        );
        assert_eq!(
            parse_runtime_log_pid("zephyr-mihomo-12345-1700000-retry.log"),
            Some(12345)
        );
        assert_eq!(parse_runtime_log_pid("2026-12-08.log"), None);
        assert_eq!(parse_runtime_log_pid("zephyr-mihomo-abc-1-run.log"), None);
        assert_eq!(
            parse_runtime_log_pid("zephyr-mihomo-+0-1000-0-run.log"),
            None
        );
        assert_eq!(
            parse_runtime_log_pid("zephyr-mihomo-0-1000-0-run.log"),
            None
        );
        assert_eq!(
            parse_runtime_log_pid("zephyr-mihomo-12345-+1000-0-run.log"),
            None
        );
        assert_eq!(parse_runtime_log_pid("zephyr-mihomo-12345-notes.log"), None);
        assert_eq!(
            parse_runtime_log_pid("zephyr-mihomo-12345-1700000-other.log"),
            None
        );

        let dir = tempfile::tempdir().unwrap();
        let fallback_dir = tempfile::tempdir().unwrap();
        let runtime_dir = runtime_core_logs_dir(dir.path());
        std::fs::create_dir_all(&runtime_dir).unwrap();

        let dead_pid = find_dead_pid();
        let stale = runtime_dir.join(format!("zephyr-mihomo-{dead_pid}-1000-0-run.log"));
        let current = runtime_dir.join(format!(
            "zephyr-mihomo-{}-2000-0-run.log",
            std::process::id()
        ));
        let unrelated = runtime_dir.join("notes.txt");
        std::fs::write(&stale, "old").unwrap();
        std::fs::write(&current, "live").unwrap();
        std::fs::write(&unrelated, "keep").unwrap();

        cleanup_stale_runtime_core_logs_with_fallback(dir.path(), fallback_dir.path());

        assert!(!stale.exists(), "stale session log should be removed");
        assert!(
            current.exists(),
            "live process runtime log must not be deleted by startup cleanup"
        );
        assert!(unrelated.exists(), "unrelated files must not be touched");

        // Verify ephemeral start log opens inside canonical logs/core/runtime (not fallback).
        let (file, generated) =
            open_core_log_for_start_with_fallback(dir.path(), fallback_dir.path(), "run", false)
                .expect("log must open");
        let canon_runtime = std::fs::canonicalize(&runtime_dir).unwrap();
        assert_eq!(generated.parent(), Some(canon_runtime.as_path()));
        drop(file);

        // If `logs/core/runtime` cannot be created/opened (e.g. a regular file blocks the
        // directory path), opening must fall back to the fallback directory and return the
        // actual opened file path.
        let blocked_dir = tempfile::tempdir().unwrap();
        let logs_core = blocked_dir.path().join("logs").join("core");
        std::fs::create_dir_all(&logs_core).unwrap();
        std::fs::write(logs_core.join("runtime"), "blocker").unwrap();

        let (fallback_file, fallback_path) = open_core_log_for_start_with_fallback(
            blocked_dir.path(),
            fallback_dir.path(),
            "run",
            false,
        )
        .expect("fallback to temp dir must open a valid log handle");
        assert_eq!(fallback_path.parent(), Some(fallback_dir.path()));
        drop(fallback_file);
        let _ = std::fs::remove_file(&fallback_path);
    }

    #[test]
    fn test_redirected_runtime_dir_is_not_written_or_cleaned() {
        use super::super::core_process::{
            cleanup_stale_runtime_core_logs_with_fallback, open_core_log_for_start_with_fallback,
        };

        let app_dir = tempfile::tempdir().unwrap();
        let outside_dir = tempfile::tempdir().unwrap();
        let fallback_dir = tempfile::tempdir().unwrap();
        let logs_core = app_dir.path().join("logs").join("core");
        std::fs::create_dir_all(&logs_core).unwrap();
        let redirected = logs_core.join("runtime");

        let dead_pid = find_dead_pid();
        let outside_file = outside_dir
            .path()
            .join(format!("zephyr-mihomo-{dead_pid}-1000-0-run.log"));
        std::fs::write(&outside_file, "outside").unwrap();

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(outside_dir.path(), &redirected).unwrap();
        }
        #[cfg(target_os = "windows")]
        {
            let status = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(&redirected)
                .arg(outside_dir.path())
                .status()
                .unwrap();
            assert!(status.success(), "mklink /J must succeed");
        }

        // Startup cleanup must NOT delete files through the redirected directory.
        cleanup_stale_runtime_core_logs_with_fallback(app_dir.path(), fallback_dir.path());
        assert!(
            outside_file.exists(),
            "cleanup must not delete files inside a redirected runtime directory"
        );

        // Opening an ephemeral log must reject the redirected directory and fall back.
        let (file, opened_path) = open_core_log_for_start_with_fallback(
            app_dir.path(),
            fallback_dir.path(),
            "run",
            false,
        )
        .expect("fallback log must open");
        assert_eq!(opened_path.parent(), Some(fallback_dir.path()));
        drop(file);
        let _ = std::fs::remove_file(&opened_path);
    }

    #[test]
    fn test_resolve_core_log_path_distinguishes_idle_from_open_failure() {
        assert_eq!(
            resolve_core_log_path_for_read(Some("/tmp/core.log"), true),
            Ok("/tmp/core.log")
        );
        let idle_err = resolve_core_log_path_for_read(None, false).unwrap_err();
        assert!(
            idle_err.contains("core not started"),
            "idle core should report benign not-started error: {idle_err}"
        );
        let running_err = resolve_core_log_path_for_read(None, true).unwrap_err();
        assert!(
            !running_err.contains("core not started") && !running_err.contains("No log file"),
            "running core without log handle must surface a real open failure: {running_err}"
        );
    }

    #[test]
    fn test_redirected_persistent_dir_falls_back_to_ephemeral_log() {
        use super::super::core_process::open_core_log_for_start_with_fallback;

        let app_dir = tempfile::tempdir().unwrap();
        let outside_dir = tempfile::tempdir().unwrap();
        let fallback_dir = tempfile::tempdir().unwrap();
        let logs_dir = app_dir.path().join("logs");
        std::fs::create_dir_all(&logs_dir).unwrap();
        let redirected_core = logs_dir.join("core");

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(outside_dir.path(), &redirected_core).unwrap();
        }
        #[cfg(target_os = "windows")]
        {
            let status = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(&redirected_core)
                .arg(outside_dir.path())
                .status()
                .unwrap();
            assert!(status.success(), "mklink /J must succeed");
        }

        // Redirected persistent logs/core must not write outside app_data_dir and
        // must fall through to fallback ephemeral capture instead of returning None.
        let (file, opened_path) =
            open_core_log_for_start_with_fallback(app_dir.path(), fallback_dir.path(), "run", true)
                .expect("redirected persistent dir must fall back to ephemeral log");
        assert_eq!(opened_path.parent(), Some(fallback_dir.path()));
        assert!(
            std::fs::read_dir(outside_dir.path())
                .unwrap()
                .next()
                .is_none(),
            "no files may be written into the redirected outside directory"
        );
        drop(file);
        let _ = std::fs::remove_file(&opened_path);
    }

    #[test]
    fn test_redirected_fallback_dir_is_not_cleaned() {
        use super::super::core_process::cleanup_stale_runtime_core_logs_with_fallback;

        let app_dir = tempfile::tempdir().unwrap();
        let outside_dir = tempfile::tempdir().unwrap();
        let link_parent = tempfile::tempdir().unwrap();
        let redirected_fallback = link_parent.path().join("fallback_link");

        let dead_pid = find_dead_pid();
        let outside_file = outside_dir
            .path()
            .join(format!("zephyr-mihomo-{dead_pid}-1000-0-run.log"));
        std::fs::write(&outside_file, "outside").unwrap();

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(outside_dir.path(), &redirected_fallback).unwrap();
        }
        #[cfg(target_os = "windows")]
        {
            let status = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(&redirected_fallback)
                .arg(outside_dir.path())
                .status()
                .unwrap();
            assert!(status.success(), "mklink /J must succeed");
        }

        cleanup_stale_runtime_core_logs_with_fallback(app_dir.path(), &redirected_fallback);
        assert!(
            outside_file.exists(),
            "cleanup must not delete files inside a redirected fallback directory"
        );
    }

    #[test]
    fn test_read_log_oversized_line_truncated_and_advances_offset() {
        let oversized = "x".repeat(100 * 1024);
        let content = format!("{oversized}\nWARN [TUN] after-oversized\n");
        let file = create_temp_log_file(&content);

        let first = read_log_file(file.path(), 0, 1).unwrap();
        assert_eq!(first.lines.len(), 1);
        assert_eq!(first.lines[0], local_line(b""));
        assert_eq!(first.next_offset, (oversized.len() + 1) as u64);
        assert!(first.has_more);

        let second = read_log_file(file.path(), first.next_offset, 10).unwrap();
        assert_eq!(second.lines, ["time=\"\" level=warning msg=\"TUN\"\n"]);
        assert!(!second.has_more);
        assert_eq!(second.next_offset, second.file_size);
    }

    #[test]
    fn test_symlinked_app_data_dir_preserves_persistent_and_runtime_logging() {
        use super::super::core_process::open_core_log_for_start_with_fallback;

        let real_app_data = tempfile::tempdir().unwrap();
        let link_parent = tempfile::tempdir().unwrap();
        let fallback_dir = tempfile::tempdir().unwrap();
        let linked_app_data = link_parent.path().join("linked_app_data");

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(real_app_data.path(), &linked_app_data).unwrap();
        }
        #[cfg(target_os = "windows")]
        {
            let status = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(&linked_app_data)
                .arg(real_app_data.path())
                .status()
                .unwrap();
            assert!(status.success(), "mklink /J must succeed");
        }

        let canon_real = std::fs::canonicalize(real_app_data.path()).unwrap();

        let (persistent_file, persistent_path) = open_core_log_for_start_with_fallback(
            &linked_app_data,
            fallback_dir.path(),
            "run",
            true,
        )
        .expect("persistent log must open under symlinked app_data_dir");
        assert_eq!(
            persistent_path.parent(),
            Some(canon_real.join("logs").join("core").as_path())
        );
        drop(persistent_file);

        let (runtime_file, runtime_path) = open_core_log_for_start_with_fallback(
            &linked_app_data,
            fallback_dir.path(),
            "run",
            false,
        )
        .expect("runtime log must open under symlinked app_data_dir");
        assert_eq!(
            runtime_path.parent(),
            Some(
                canon_real
                    .join("logs")
                    .join("core")
                    .join("runtime")
                    .as_path()
            )
        );
        drop(runtime_file);
    }

    #[test]
    fn test_windows_reparse_tag_name_surrogate_classification() {
        use super::super::core_process::is_name_surrogate_reparse_tag;

        // Symlinks and NTFS mount points / junctions set the name-surrogate bit (0x2000_0000).
        assert!(is_name_surrogate_reparse_tag(0xA000_000C)); // IO_REPARSE_TAG_SYMLINK
        assert!(is_name_surrogate_reparse_tag(0xA000_0003)); // IO_REPARSE_TAG_MOUNT_POINT
                                                             // Cloud Files placeholders (OneDrive / iCloud) do not redirect paths and must be allowed.
        assert!(!is_name_surrogate_reparse_tag(0x9000_001A)); // IO_REPARSE_TAG_CLOUD
        assert!(!is_name_surrogate_reparse_tag(0x9000_101A)); // IO_REPARSE_TAG_CLOUD_1
        assert!(!is_name_surrogate_reparse_tag(0x8000_001B)); // IO_REPARSE_TAG_APPEXECLINK
    }
}
