//! Support archives contain aggregate counts only. Treat all files as
//! untrusted, including rotated logs from before capture was filtered.
use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::{self, BufReader, Read as _, Write as _},
    path::Path,
};
use zephyr_core::event::codes;
use zephyr_kernel::exit::OutputEvent;

use super::{
    core_log::read_record,
    core_process::{open_log_file_for_read, resolve_safe_logs_subdir},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Severity {
    Trace,
    Debug,
    Info,
    Warn,
    Error,
    Fatal,
}

impl Severity {
    fn parse(value: &str) -> Option<Self> {
        match value.to_ascii_lowercase().as_str() {
            "trace" => Some(Self::Trace),
            "debug" => Some(Self::Debug),
            "info" => Some(Self::Info),
            "warn" | "warning" => Some(Self::Warn),
            "error" => Some(Self::Error),
            "fatal" | "panic" => Some(Self::Fatal),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Category {
    App(u16),
    Core(&'static str),
}

fn record(line: &str, app: bool) -> Option<(Severity, Category)> {
    // The application writer emits [date time] [SEVERITY] [module] (#code).
    // Only trust positions in the header. Ignore arbitrary continuation text.
    let mut header = line.split_ascii_whitespace();
    let mut severity = None;
    let mut app_code = 0;
    if line.starts_with('[') {
        for field in header.by_ref().take(3) {
            severity = field
                .strip_prefix('[')
                .and_then(|s| s.strip_suffix(']'))
                .and_then(Severity::parse);
            if severity.is_some() {
                break;
            }
        }
        if app {
            app_code = header
                .nth(1)
                .and_then(|s| s.strip_prefix("(#"))
                .and_then(|s| s.strip_suffix(')'))
                .and_then(|s| s.parse().ok())
                .unwrap_or(0);
        }
    } else if line.starts_with('{') {
        #[derive(serde::Deserialize)]
        struct Header<'a> {
            level: &'a str,
            code: Option<u16>,
        }
        if let Ok(parsed) = serde_json::from_str::<Header<'_>>(line) {
            severity = Severity::parse(parsed.level);
            app_code = parsed.code.unwrap_or(0);
        }
    } else {
        severity = header
            .take(3)
            .find_map(|field| field.strip_prefix("level=").and_then(Severity::parse));
    }
    if app {
        return Some((severity?, Category::App(codes::diagnostic(app_code).0)));
    }
    let event = OutputEvent::from_log(line);
    Some((
        severity.or_else(|| Severity::parse(event.level()))?,
        Category::Core(event.code()),
    ))
}

fn date(value: &str) -> Option<chrono::NaiveDate> {
    (value.len() == 10
        && value.as_bytes().get(4) == Some(&b'-')
        && value.as_bytes().get(7) == Some(&b'-'))
    .then(|| chrono::NaiveDate::parse_from_str(value, "%Y-%m-%d").ok())
    .flatten()
}

/// Exactly the daily file and the writer's numbered rotations (2 through 99).
pub(super) fn log_date(path: &Path) -> Option<chrono::NaiveDate> {
    let stem = path.file_name()?.to_str()?.strip_suffix(".log")?;
    if stem.len() != 10 {
        let seq = stem.get(10..)?.strip_prefix('-')?;
        if seq.starts_with('0')
            || !seq.bytes().all(|b| b.is_ascii_digit())
            || !matches!(seq.parse::<u8>(), Ok(2..=99))
        {
            return None;
        }
    }
    date(stem.get(..10)?)
}

#[derive(Default)]
pub(super) struct Summary(BTreeMap<(Severity, Category), u64>);

impl Summary {
    fn add(&mut self, file: File, app: bool, minimum: Severity) -> io::Result<()> {
        let length = file.metadata()?.len();
        let mut reader = BufReader::new(file.take(length));
        let mut buf = Vec::new();
        while read_record(&mut reader, &mut buf)? != 0 {
            let Some(key) = record(&String::from_utf8_lossy(&buf), app) else {
                continue;
            };
            if key.0 >= minimum {
                *self.0.entry(key).or_default() += 1;
            }
        }
        Ok(())
    }

    pub(super) fn collect(
        base: &Path,
        source: &str,
        from: &str,
        to: &str,
        level: Option<&str>,
    ) -> Result<Self, &'static str> {
        let range = date(from).ok_or("Invalid start date")?..=date(to).ok_or("Invalid end date")?;
        if range.is_empty() || !matches!(source, "app" | "core" | "all") {
            return Err("Invalid log selection");
        }
        let minimum = match level {
            None | Some("") => Severity::Trace,
            Some(value) if value.eq_ignore_ascii_case("all") => Severity::Trace,
            Some(value) => Severity::parse(value).ok_or("Invalid log level")?,
        };
        let mut summary = Self::default();
        for name in ["app", "core"] {
            if source != "all" && name != source {
                continue;
            }
            let Some(dir) = resolve_safe_logs_subdir(base, &["logs", name], false) else {
                continue;
            };
            for entry in fs::read_dir(dir).map_err(|_error| "Cannot list log files")? {
                let path = entry.map_err(|_error| "Cannot inspect log file")?.path();
                if log_date(&path).is_some_and(|day| range.contains(&day)) {
                    let file = open_log_file_for_read(&path)
                        .map_err(|_error| "Cannot safely open log file")?;
                    summary
                        .add(file, name == "app", minimum)
                        .map_err(|_error| "Cannot read log file")?;
                }
            }
        }
        if summary.0.is_empty() {
            return Err("No matching diagnostics for this date range and level");
        }
        Ok(summary)
    }

    pub(super) fn save(&self, path: &Path) -> io::Result<()> {
        let dir = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
        let mut temp = tempfile::NamedTempFile::new_in(dir)?;
        let mut archive = zip::ZipWriter::new(temp.as_file_mut());
        archive.start_file(
            "diagnostics.tsv",
            zip::write::SimpleFileOptions::default().last_modified_time(zip::DateTime::default()),
        )?;
        writeln!(archive, "source\tlevel\tcode\tcount")?;
        for ((severity, category), count) in &self.0 {
            match category {
                Category::App(code) => writeln!(archive, "app\t{severity:?}\t{code}\t{count}")?,
                Category::Core(code) => writeln!(archive, "core\t{severity:?}\t{code}\t{count}")?,
            }
        }
        archive.finish()?.sync_all()?;
        temp.persist(path)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: &str = "2026-12-26";

    #[test]
    fn archive_contains_only_aggregate_codes_and_counts() -> Result<(), Box<dyn std::error::Error>>
    {
        let root = tempfile::tempdir()?;
        let app = root.path().join("logs/app");
        let core = root.path().join("logs/core");
        fs::create_dir_all(&app)?;
        fs::create_dir_all(&core)?;
        let mut file = File::create(app.join("2026-12-26.log"))?;
        writeln!(file, "[2026-12-26 13:00] [ERROR] [core] (#1001) secret")?;
        writeln!(
            file,
            "https://password.invalid/ [FATAL]\n[WARN] [secret] (#12345) token"
        )?;
        writeln!(file, "[INFO] [core] (#1002) details [ERROR]")?;
        writeln!(file, r#"{{"level":"error","code":1001,"message":"token"}}"#)?;
        drop(file);
        for invalid in [
            "2026-12-26-token.log",
            "2026-12-26-01.log",
            "2026-12-25.log",
        ] {
            fs::write(app.join(invalid), "[FATAL] [secret] (#1001) token")?;
        }
        let mut oversized = b"level=error [DNS] url=".to_vec();
        oversized.resize(1024 * 1024, 0xff);
        oversized.extend_from_slice(b"\nlevel=warning msg=\"TCP\"\nDEBUG [TCP] secret");
        fs::write(core.join("2026-12-26-2.log"), oversized)?;
        let summary = Summary::collect(root.path(), "all", DAY, DAY, Some("WARN"))?;
        let output = root.path().join("support.zip");
        summary.save(&output)?;
        let mut archive = zip::ZipArchive::new(File::open(output)?)?;
        assert_eq!(archive.len(), 1);
        let mut body = String::new();
        archive
            .by_name("diagnostics.tsv")?
            .read_to_string(&mut body)?;
        assert_eq!(body, "source\tlevel\tcode\tcount\napp\tWarn\t0\t1\ncore\tWarn\tTCP\t1\napp\tError\t1001\t2\ncore\tError\tDNS\t1\n");
        let app_only = Summary::collect(root.path(), "app", DAY, DAY, None)?;
        assert_eq!(app_only.0.len(), 3);
        let core_only = Summary::collect(root.path(), "core", DAY, DAY, Some("all"))?;
        assert_eq!(core_only.0.len(), 3);
        assert!(Summary::collect(root.path(), "app", DAY, DAY, Some("fatal")).is_err());
        assert!(Summary::collect(root.path(), "all", DAY, DAY, Some("garbage")).is_err());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn links_to_other_files_and_directories_are_refused() -> io::Result<()> {
        use std::os::unix::fs::symlink;
        let root = tempfile::tempdir()?;
        let other = tempfile::tempdir()?;
        let path = other.path().join("2026-12-26.log");
        fs::write(&path, "[FATAL] [core] (#1001) token")?;
        let app = root.path().join("logs/app");
        fs::create_dir_all(&app)?;
        symlink(path, app.join("2026-12-26.log"))?;
        symlink(other.path(), root.path().join("logs/core"))?;
        for source in ["app", "core"] {
            assert!(Summary::collect(root.path(), source, DAY, DAY, None).is_err());
        }
        Ok(())
    }
}
