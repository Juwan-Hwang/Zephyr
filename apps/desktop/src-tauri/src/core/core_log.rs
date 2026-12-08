use tauri::State;

use super::{MihomoState, ReadLogResult};

/// Drain bytes from `reader` through the next `'\n'` (or EOF) without heap allocation,
/// returning the number of bytes consumed.
fn discard_until_newline<R: std::io::BufRead>(reader: &mut R) -> Result<u64, String> {
    let mut skipped: u64 = 0;
    loop {
        let chunk = reader
            .fill_buf()
            .map_err(|e| format!("Failed to read log: {e}"))?;
        if chunk.is_empty() {
            return Ok(skipped);
        }
        if let Some(pos) = chunk.iter().position(|&b| b == b'\n') {
            let consume_len = pos + 1;
            reader.consume(consume_len);
            return Ok(skipped + consume_len as u64);
        }
        let chunk_len = chunk.len();
        reader.consume(chunk_len);
        skipped += chunk_len as u64;
    }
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
    let file = std::fs::File::open(path).map_err(|e| format!("Failed to open log file: {e}"))?;

    let metadata = file
        .metadata()
        .map_err(|e| format!("Failed to read log metadata: {e}"))?;
    let file_size = metadata.len();

    // Detect log rotation: if the requested offset exceeds the current file size,
    // the file was likely rotated. Signal the frontend to reset.
    let rotated = start_offset > file_size;

    use std::io::{BufRead as _, Read as _, Seek as _, SeekFrom};
    let mut reader = std::io::BufReader::new(file);

    if start_offset > 0 && !rotated {
        reader
            .seek(SeekFrom::Start(start_offset))
            .map_err(|e| e.to_string())?;
    }

    let capped_max_lines = max_lines.min(2000);
    let mut lines = Vec::with_capacity(capped_max_lines);
    let mut bytes_read = if rotated { 0 } else { start_offset };

    const MAX_LINE_LENGTH: usize = 64 * 1024; // 64 KB per line

    // Read raw bytes with a hard per-line cap: an offset can land inside a
    // multi-byte character, the core may log non-UTF-8 text, and a single
    // oversized line without '\n' must not cause unbounded allocation.
    let mut buf = Vec::new();
    for _ in 0..capped_max_lines {
        buf.clear();
        let read_limit = (MAX_LINE_LENGTH + 1) as u64;
        match reader.by_ref().take(read_limit).read_until(b'\n', &mut buf) {
            Ok(0) => break,
            Ok(n) => {
                bytes_read += n as u64;
                if n > MAX_LINE_LENGTH && buf.last() != Some(&b'\n') {
                    bytes_read += discard_until_newline(&mut reader)?;
                }
                let truncated = buf.len() > MAX_LINE_LENGTH;
                if truncated {
                    buf.truncate(MAX_LINE_LENGTH);
                }
                let mut line = String::from_utf8_lossy(&buf).into_owned();
                if truncated {
                    line.push_str("... [truncated]");
                }
                lines.push(line);
            }
            Err(e) => return Err(format!("Failed to read log: {e}")),
        }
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
    state: State<'_, MihomoState>,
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
    fn test_offset_inside_multibyte_char() {
        let file = create_temp_log_file("节点一\nsecond\n");
        // Byte 1 is inside the first three-byte character.
        let result = read_log_file(file.path(), 1, 10).unwrap();
        assert_eq!(result.lines.len(), 2);
        assert_eq!(result.lines[1], "second\n");
    }

    fn create_temp_log_file(content: &str) -> tempfile::NamedTempFile {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        write!(file, "{content}").unwrap();
        file
    }

    #[test]
    fn test_read_log_from_start() {
        let file = create_temp_log_file("line1\nline2\nline3\n");
        let result = read_log_file(file.path(), 0, 100).unwrap();
        assert_eq!(result.lines.len(), 3);
        assert_eq!(result.lines[0], "line1\n");
        assert_eq!(result.lines[1], "line2\n");
        assert_eq!(result.lines[2], "line3\n");
        assert!(!result.has_more);
        assert!(!result.rotated);
    }

    #[test]
    fn test_read_log_with_offset() {
        let file = create_temp_log_file("line1\nline2\nline3\n");
        let result = read_log_file(file.path(), 6, 100).unwrap();
        assert_eq!(result.lines.len(), 2);
        assert_eq!(result.lines[0], "line2\n");
        assert_eq!(result.lines[1], "line3\n");
    }

    #[test]
    fn test_read_log_limit_lines() {
        let file = create_temp_log_file("a\nb\nc\nd\ne\n");
        let result = read_log_file(file.path(), 0, 2).unwrap();
        assert_eq!(result.lines.len(), 2);
        assert_eq!(result.lines[0], "a\n");
        assert_eq!(result.lines[1], "b\n");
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
        assert!(read_res.lines[0].contains("core started"));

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
        let content = format!("{oversized}\nafter-oversized\n");
        let file = create_temp_log_file(&content);

        let first = read_log_file(file.path(), 0, 1).unwrap();
        assert_eq!(first.lines.len(), 1);
        assert!(first.lines[0].ends_with("... [truncated]"));
        assert_eq!(first.lines[0].len(), 64 * 1024 + "... [truncated]".len());
        assert_eq!(first.next_offset, (oversized.len() + 1) as u64);
        assert!(first.has_more);

        let second = read_log_file(file.path(), first.next_offset, 10).unwrap();
        assert_eq!(second.lines, vec!["after-oversized\n"]);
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
