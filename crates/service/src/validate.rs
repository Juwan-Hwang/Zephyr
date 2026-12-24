//! Checks on a start request, before the service acts on it.
//!
//! Every path here is a Windows path held as a string, so the checks run (and
//! are tested) on any platform.

use crate::protocol::StartCore;

/// Most extra arguments a start may carry.
const MAX_ARGS: usize = 64;
/// Longest single argument.
const MAX_ARG_CHARS: usize = 4096;
/// Longest path accepted.
const MAX_PATH_CHARS: usize = 1024;

/// Why a start request was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Invalid {
    /// `core_dir` is not the caller's own core directory.
    CoreDir,
    /// Too many arguments, one too long, or one with a NUL.
    Args,
    /// An argument the service sets itself, or one that redirects the core.
    ReservedArg(String),
    /// The log path is not a plain absolute `.log` file path on a drive.
    LogPath,
    /// The expected core hash is not a SHA-256 in hex.
    CoreHash,
}

impl std::fmt::Display for Invalid {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::CoreDir => write!(f, "core directory is not the caller's own"),
            Self::Args => write!(f, "too many or overlong arguments"),
            Self::ReservedArg(arg) => write!(f, "argument '{arg}' is not allowed"),
            Self::LogPath => write!(f, "log path is not an absolute .log file path"),
            Self::CoreHash => write!(f, "expected core hash is not a hex SHA-256"),
        }
    }
}

impl std::error::Error for Invalid {}

/// A start request that passed [`validate_start`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidStart {
    /// The caller's core directory, as the service resolved it.
    pub core_dir: String,
    /// Extra arguments, trimmed, empty ones dropped.
    pub args: Vec<String>,
    /// The log file, if any.
    pub log_path: Option<String>,
    /// SHA-256 the core must have, in lower-case hex, when the app sent one.
    pub expected_core_sha256: Option<String>,
}

/// Check `request` against `expected_core_dir`, the caller's
/// `%APPDATA%\com.zephyr.desktop\core` as the service resolved it from the
/// caller's token. The request's own directory is only compared with it,
/// never used: the result carries the resolved one.
///
/// # Errors
/// The first check that failed.
pub fn validate_start(request: &StartCore, expected_core_dir: &str) -> Result<ValidStart, Invalid> {
    let core_dir = without_verbatim_prefix(&request.core_dir);
    if !is_plain_drive_path(core_dir) || !same_windows_path(core_dir, expected_core_dir) {
        return Err(Invalid::CoreDir);
    }
    let args = validate_args(&request.args)?;
    let log_path = match request.log_path.as_deref().map(without_verbatim_prefix) {
        Some(path) if is_log_file_path(path) => Some(path.to_owned()),
        Some(_) => return Err(Invalid::LogPath),
        None => None,
    };
    let expected_core_sha256 = match request.expected_core_sha256.as_deref() {
        Some(hash) if crate::copy::is_sha256_hex(hash) => Some(hash.to_ascii_lowercase()),
        Some(_) => return Err(Invalid::CoreHash),
        None => None,
    };
    Ok(ValidStart {
        core_dir: expected_core_dir.to_owned(),
        args,
        log_path,
        expected_core_sha256,
    })
}

/// Extra core arguments, trimmed and without empty ones.
///
/// # Errors
/// [`Invalid::Args`] for too many or overlong ones or a NUL,
/// [`Invalid::ReservedArg`] for a flag in
/// [`RESERVED_FLAGS`](crate::core_args::RESERVED_FLAGS).
pub fn validate_args(args: &[String]) -> Result<Vec<String>, Invalid> {
    if args.len() > MAX_ARGS {
        return Err(Invalid::Args);
    }
    let mut valid = Vec::with_capacity(args.len());
    for arg in args {
        let trimmed = arg.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.chars().count() > MAX_ARG_CHARS || trimmed.contains('\0') {
            return Err(Invalid::Args);
        }
        if crate::core_args::is_reserved_flag(trimmed) {
            return Err(Invalid::ReservedArg(
                crate::core_args::flag_name(trimmed).to_owned(),
            ));
        }
        valid.push(trimmed.to_owned());
    }
    Ok(valid)
}

/// `path` without the `\\?\` prefix of a drive path (`\\?\C:\...`, as
/// `std::fs::canonicalize` returns them), which names the same file; any
/// other path unchanged, so the checks below still see (and refuse) every
/// other prefix.
#[must_use]
pub fn without_verbatim_prefix(path: &str) -> &str {
    path.strip_prefix(r"\\?\")
        .filter(|rest| {
            let mut chars = rest.chars();
            matches!(
                (chars.next(), chars.next(), chars.next()),
                (Some(drive), Some(':'), Some('\\')) if drive.is_ascii_alphabetic()
            )
        })
        .unwrap_or(path)
}

/// A Windows path in one form for comparison: backslashes only, no trailing
/// separator, lower case (Windows paths ignore case).
#[must_use]
pub fn normalize_windows_path(path: &str) -> String {
    path.replace('/', "\\")
        .trim_end_matches('\\')
        .to_lowercase()
}

/// Whether two Windows paths name the same location, spelled alike up to
/// case, slash direction and a trailing separator.
#[must_use]
pub fn same_windows_path(a: &str, b: &str) -> bool {
    let left = normalize_windows_path(a);
    !left.is_empty() && left == normalize_windows_path(b)
}

/// Whether `path` is an absolute path on a drive (`C:\...`) with nothing that
/// redirects it: no `.`/`..` component, no `\\?\`, `\\.\` or UNC prefix, no
/// alternate data stream (`:` past the drive), no NUL, and not overlong.
#[must_use]
pub fn is_plain_drive_path(path: &str) -> bool {
    if path.chars().count() > MAX_PATH_CHARS || path.contains('\0') {
        return false;
    }
    let normalized = path.replace('/', "\\");
    let mut chars = normalized.chars();
    let (Some(drive), Some(':'), Some('\\')) = (chars.next(), chars.next(), chars.next()) else {
        return false;
    };
    if !drive.is_ascii_alphabetic() {
        return false;
    }
    let rest = chars.as_str();
    !rest.contains(':')
        && rest
            .split('\\')
            .all(|component| component != "." && component != "..")
}

/// Whether `path` is a plain drive path (see [`is_plain_drive_path`]) to a
/// file whose name ends in `.log`.
#[must_use]
pub fn is_log_file_path(path: &str) -> bool {
    if !is_plain_drive_path(path) {
        return false;
    }
    let normalized = path.replace('/', "\\");
    normalized
        .rsplit('\\')
        .next()
        .is_some_and(|name| name.len() > ".log".len() && name.to_lowercase().ends_with(".log"))
}

/// The caller's core directory under its roaming application data folder.
#[must_use]
pub fn expected_core_dir(roaming_app_data: &str) -> String {
    format!(
        "{}\\{}\\core",
        roaming_app_data.trim_end_matches(['\\', '/']),
        crate::protocol::APP_IDENTIFIER
    )
}

/// Quote one argument for a Windows command line, so the C runtime's parser
/// (which Go programs follow too) reads it back unchanged.
#[must_use]
pub fn quote_windows_arg(arg: &str) -> String {
    if !arg.is_empty() && !arg.contains([' ', '\t', '\n', '\u{b}', '"']) {
        return arg.to_owned();
    }
    let mut quoted = String::with_capacity(arg.len() + 2);
    quoted.push('"');
    let mut backslashes = 0_usize;
    for c in arg.chars() {
        match c {
            '\\' => backslashes += 1,
            '"' => {
                // Backslashes before a quote are doubled, and the quote escaped.
                quoted.push_str(&"\\".repeat(backslashes * 2 + 1));
                quoted.push('"');
                backslashes = 0;
            }
            other => {
                quoted.push_str(&"\\".repeat(backslashes));
                quoted.push(other);
                backslashes = 0;
            }
        }
    }
    // Backslashes before the closing quote are doubled.
    quoted.push_str(&"\\".repeat(backslashes * 2));
    quoted.push('"');
    quoted
}

/// The core's command line: the executable, then `-d . -f run_config.yaml`
/// (the core runs in its core directory, as when the app starts it), then the
/// extra arguments.
#[must_use]
pub fn core_command_line(exe: &str, args: &[String]) -> String {
    let fixed = ["-d", ".", "-f", "run_config.yaml"];
    std::iter::once(exe)
        .chain(fixed)
        .chain(args.iter().map(String::as_str))
        .map(quote_windows_arg)
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::{
        core_command_line, expected_core_dir, is_log_file_path, is_plain_drive_path,
        quote_windows_arg, same_windows_path, validate_args, validate_start,
        without_verbatim_prefix, Invalid, ValidStart,
    };
    use crate::protocol::StartCore;

    const CORE: &str = r"C:\Users\me\AppData\Roaming\com.zephyr.desktop\core";

    fn start(core_dir: &str, args: &[&str], log: Option<&str>) -> StartCore {
        StartCore {
            core_dir: core_dir.to_owned(),
            args: args.iter().map(|a| (*a).to_owned()).collect(),
            log_path: log.map(str::to_owned),
            expected_core_sha256: None,
        }
    }

    #[test]
    fn a_normal_start_passes_with_the_resolved_directory() {
        let request = start(
            r"c:/users/ME/AppData/Roaming/com.zephyr.desktop/core/",
            &[" -m ", ""],
            Some(r"C:\Users\me\AppData\Roaming\com.zephyr.desktop\logs\core\2026-01-01.log"),
        );
        assert_eq!(
            validate_start(&request, CORE),
            Ok(ValidStart {
                core_dir: CORE.to_owned(),
                args: vec!["-m".to_owned()],
                log_path: request.log_path.clone(),
                expected_core_sha256: None,
            })
        );
    }

    #[test]
    fn the_expected_core_hash_is_checked_and_lower_cased() {
        let hash = "AB".repeat(32);
        let mut request = start(CORE, &[], None);
        request.expected_core_sha256 = Some(hash.clone());
        assert_eq!(
            validate_start(&request, CORE).map(|valid| valid.expected_core_sha256),
            Ok(Some(hash.to_ascii_lowercase()))
        );
        for bad in ["", "ab", &"g".repeat(64), &"a".repeat(65)] {
            request.expected_core_sha256 = Some(bad.to_owned());
            assert_eq!(
                validate_start(&request, CORE),
                Err(Invalid::CoreHash),
                "{bad}"
            );
        }
    }

    #[test]
    fn another_directory_is_refused() {
        for dir in [
            r"C:\Users\other\AppData\Roaming\com.zephyr.desktop\core",
            r"C:\Users\me\AppData\Roaming\com.zephyr.desktop\core\..\..\x",
            r"\\?\C:\Users\me\AppData\Roaming\com.zephyr.desktop\core\..\x",
            r"\\?\UNC\server\share\core",
            r"\\server\share\core",
            "",
        ] {
            assert_eq!(
                validate_start(&start(dir, &[], None), CORE),
                Err(Invalid::CoreDir),
                "{dir}"
            );
        }
    }

    #[test]
    fn canonical_drive_paths_are_read_without_their_prefix() {
        // What std::fs::canonicalize returns on Windows.
        let request = start(
            &format!(r"\\?\{CORE}"),
            &[],
            Some(r"\\?\C:\Users\me\AppData\Roaming\com.zephyr.desktop\logs\core\a.log"),
        );
        assert_eq!(
            validate_start(&request, CORE),
            Ok(ValidStart {
                core_dir: CORE.to_owned(),
                args: vec![],
                log_path: Some(
                    r"C:\Users\me\AppData\Roaming\com.zephyr.desktop\logs\core\a.log".to_owned()
                ),
                expected_core_sha256: None,
            })
        );
        assert_eq!(
            without_verbatim_prefix(r"\\?\UNC\s\x.log"),
            r"\\?\UNC\s\x.log"
        );
        assert_eq!(without_verbatim_prefix(r"\\?\C:x.log"), r"\\?\C:x.log");
        let unc = start(CORE, &[], Some(r"\\?\UNC\server\share\a.log"));
        assert_eq!(validate_start(&unc, CORE), Err(Invalid::LogPath));
    }

    #[test]
    fn reserved_flags_are_refused_in_every_spelling() {
        for arg in [
            "-d",
            "--directory=C:\\x",
            "-F",
            "-config=YWJj",
            "--config",
            "-ext-ctl=0.0.0.0:9090",
            "--external-controller",
            "-ext-ctl-pipe",
            "-ext-ui=C:\\ui",
            "-secret",
            "--SECRET=x",
        ] {
            assert_eq!(
                validate_args(&[arg.to_owned()]),
                Err(Invalid::ReservedArg(
                    crate::core_args::flag_name(arg).to_owned()
                )),
                "{arg}"
            );
        }
        assert_eq!(
            validate_args(&["-m".to_owned(), "-debug".to_owned(), "d".to_owned()]),
            Ok(vec!["-m".to_owned(), "-debug".to_owned(), "d".to_owned()])
        );
    }

    #[test]
    fn too_many_overlong_or_nul_arguments_are_refused() {
        assert_eq!(
            validate_args(&vec!["-m".to_owned(); 65]),
            Err(Invalid::Args)
        );
        assert_eq!(validate_args(&["x".repeat(4097)]), Err(Invalid::Args));
        assert_eq!(validate_args(&["a\0b".to_owned()]), Err(Invalid::Args));
    }

    #[test]
    fn only_plain_absolute_log_files_pass() {
        assert!(is_log_file_path(
            r"C:\Users\me\AppData\Local\Temp\zephyr-mihomo-1-2-3-run.log"
        ));
        assert!(is_log_file_path("D:/logs/core.LOG"));
        for path in [
            r"logs\core.log",
            r"C:\logs\..\Windows\core.log",
            r"C:\logs\.\core.log",
            r"C:\logs\core.log:stream",
            r"\\?\C:\logs\core.log",
            r"\\.\pipe\core.log",
            r"\\server\share\core.log",
            r"C:\logs\core.txt",
            r"C:\logs\.log",
            r"C:\logs\",
        ] {
            assert!(!is_log_file_path(path), "{path}");
        }
        let request = start(CORE, &[], Some(r"C:\Windows\System32\config\..\x.log"));
        assert_eq!(validate_start(&request, CORE), Err(Invalid::LogPath));
    }

    #[test]
    fn drive_paths_need_a_drive_letter() {
        assert!(is_plain_drive_path(r"z:\a"));
        assert!(!is_plain_drive_path(r"1:\a"));
        assert!(!is_plain_drive_path("C:a"));
        assert!(!is_plain_drive_path(&format!("C:\\{}", "a".repeat(1100))));
        assert!(same_windows_path(r"C:\A\b\", "c:/a/B"));
        assert!(!same_windows_path("", ""));
    }

    #[test]
    fn the_expected_core_directory_is_under_roaming_app_data() {
        assert_eq!(expected_core_dir(r"C:\Users\me\AppData\Roaming\"), CORE);
        assert_eq!(expected_core_dir(r"C:\Users\me\AppData\Roaming"), CORE);
    }

    #[test]
    fn arguments_are_quoted_for_the_c_runtime() {
        assert_eq!(quote_windows_arg("plain"), "plain");
        assert_eq!(quote_windows_arg(""), "\"\"");
        assert_eq!(quote_windows_arg("a b"), "\"a b\"");
        assert_eq!(quote_windows_arg(r#"say "hi""#), r#""say \"hi\"""#);
        assert_eq!(
            quote_windows_arg(r"C:\dir with space\"),
            r#""C:\dir with space\\""#
        );
        assert_eq!(quote_windows_arg(r#"a\"b c"#), r#""a\\\"b c""#);
        assert_eq!(quote_windows_arg(r"C:\no\spaces\"), r"C:\no\spaces\");
    }

    #[test]
    fn the_core_runs_in_its_directory_with_the_run_config() {
        assert_eq!(
            core_command_line(
                r"C:\ProgramData\Zephyr\service\core\S-1-5-21-1\zephyr-mihomo.exe",
                &["-m".to_owned(), "a b".to_owned()]
            ),
            r#"C:\ProgramData\Zephyr\service\core\S-1-5-21-1\zephyr-mihomo.exe -d . -f run_config.yaml -m "a b""#
        );
    }
}
