//! The rule for extra core arguments, shared by the service and the app.
//!
//! The app (on every platform) and the service both start the core with
//! `-d . -f run_config.yaml` and put the controller and its secret into
//! `run_config.yaml` themselves. A user's extra arguments must not override
//! any of that, nor point the core at other files or open another listener:
//! the app refuses them when they are saved and when a core starts, and the
//! service refuses a start that carries one. Pure, so it builds and is tested
//! on every platform.

/// Core flags reserved for the app and the service: the core's home directory
/// and config (`-d`, `-f`, a whole config passed inline with `-config`), and
/// its controller, controller sockets, UI and secret. Matched case-insensitively
/// with one or two leading dashes, alone or as `flag=value`.
pub const RESERVED_FLAGS: [&str; 10] = [
    "d",
    "directory",
    "f",
    "config",
    "ext-ctl",
    "external-controller",
    "ext-ctl-unix",
    "ext-ctl-pipe",
    "ext-ui",
    "secret",
];

/// Whether `arg` (already trimmed) is one of [`RESERVED_FLAGS`]: `-x`, `--x`,
/// `-x=v` or `--x=v`.
#[must_use]
pub fn is_reserved_flag(arg: &str) -> bool {
    let Some(flag) = arg.strip_prefix("--").or_else(|| arg.strip_prefix('-')) else {
        return false;
    };
    let name = flag.split_once('=').map_or(flag, |(name, _)| name);
    RESERVED_FLAGS
        .iter()
        .any(|reserved| name.eq_ignore_ascii_case(reserved))
}

/// The first argument in `args` (each trimmed) that is reserved, as written
/// after trimming.
#[must_use]
pub fn first_reserved<S: AsRef<str>>(args: &[S]) -> Option<&str> {
    args.iter()
        .map(|arg| arg.as_ref().trim())
        .find(|arg| is_reserved_flag(arg))
}

#[cfg(test)]
mod tests {
    use super::{first_reserved, is_reserved_flag};

    #[test]
    fn every_spelling_of_a_reserved_flag_is_caught() {
        for arg in [
            "-d",
            "--d",
            "--directory=C:\\x",
            "-F",
            "-f=other.yaml",
            "-config=YWJj",
            "--config",
            "-ext-ctl=0.0.0.0:9090",
            "--ext-ctl",
            "--external-controller",
            "-ext-ctl-unix=/tmp/x.sock",
            "-ext-ctl-pipe",
            "--ext-ctl-pipe=\\\\.\\pipe\\x",
            "-ext-ui=C:\\ui",
            "-secret",
            "--SECRET=x",
        ] {
            assert!(is_reserved_flag(arg), "{arg}");
        }
    }

    #[test]
    fn other_arguments_pass() {
        for arg in [
            "-m",
            "-debug",
            "d",
            "directory",
            "-t",
            "--version",
            "-dd",
            "-config-x",
            "-ext-ctl-foo",
            "---d",
            "",
            "-",
            "--",
        ] {
            assert!(!is_reserved_flag(arg), "{arg}");
        }
    }

    #[test]
    fn the_first_reserved_argument_is_reported_trimmed() {
        assert_eq!(
            first_reserved(&["-m", "  -ext-ui=x ", "-d"]),
            Some("-ext-ui=x")
        );
        assert_eq!(first_reserved(&["-m".to_owned()]), None);
        assert_eq!(first_reserved::<String>(&[]), None);
    }
}
