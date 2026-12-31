//! Exit evidence and safe diagnostics from a supervised kernel.

use serde::Serialize;

/// The class of a kernel exit. Adapters classify; the supervisor decides what
/// to do (for example check for contention and retry once on [`Self::CacheLocked`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum ExitClass {
    /// The kernel's cache database was locked or corrupt.
    CacheLocked,
    /// The service-owned process exited unsuccessfully without a stop request.
    ServiceFailure,
    /// The service-owned process returned a failing Windows exception status.
    ServiceException,
    /// Nothing the adapter recognizes.
    Unknown,
}

/// The entire allowlist for a captured line. Only host-generated times and
/// these static strings may reach a log sink. A format change loses detail
/// without exposing a URL, a controller credential or a configuration line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OutputEvent {
    level: &'static str,
    code: &'static str,
}

const CATEGORIES: &[(&str, &str)] = &[
    ("address already in use", "LISTENER_BUSY"),
    ("permission denied", "PERMISSION_DENIED"),
    ("database is locked", "CACHE_BUSY"),
    ("Parse config error", "CONFIG_REJECTED"),
    ("decode config", "CONFIG_REJECTED"),
    ("[DNS]", "DNS"),
    ("[TCP]", "TCP"),
    ("[UDP]", "UDP"),
    ("[TUN]", "TUN"),
    ("SERVICE_HEALTH_FAILED", "SERVICE_HEALTH_FAILED"),
    ("SERVICE_START_FAILED", "SERVICE_START_FAILED"),
    ("SERVICE_EXCEPTION", "SERVICE_EXCEPTION"),
    ("SERVICE_FAILURE", "SERVICE_FAILURE"),
    ("SERVICE_STOPPED", "SERVICE_STOPPED"),
];

impl OutputEvent {
    /// Project both previously filtered records and legacy third-party output.
    /// A log file may have been replaced. Never trust even a host-shaped line.
    #[must_use]
    pub fn from_log(line: &str) -> Self {
        let mut event = Self::classify(line);
        let saved = line
            .trim_end()
            .split_once(" msg=\"")
            .and_then(|(_, value)| value.strip_suffix('"'));
        if let Some((_, category)) = CATEGORIES.iter().find(|(_, known)| Some(*known) == saved) {
            event.code = category;
        }
        event
    }

    #[must_use]
    pub fn classify(line: &str) -> Self {
        let level = line.split_ascii_whitespace().take(3).find_map(|field| {
            Some(match field {
                "level=debug" | "DEBUG" => "debug",
                "level=info" | "INFO" => "info",
                "level=warn" | "level=warning" | "WARN" => "warning",
                "level=error" | "ERROR" => "error",
                "level=fatal" | "level=panic" | "FATAL" | "PANIC" => "fatal",
                _ => return None,
            })
        });
        let code = CATEGORIES
            .iter()
            .find_map(|(marker, code)| line.contains(marker).then_some(*code))
            .unwrap_or("KERNEL_OUTPUT");
        Self {
            level: level.unwrap_or("info"),
            code,
        }
    }

    #[must_use]
    pub const fn level(self) -> &'static str {
        self.level
    }

    #[must_use]
    pub const fn code(self) -> &'static str {
        self.code
    }
}

#[cfg(test)]
mod tests {
    use super::OutputEvent;

    #[test]
    fn persisted_categories_round_trip_without_accepting_arbitrary_messages() {
        for (marker, code) in super::CATEGORIES {
            let raw = OutputEvent::classify(&format!("WARN {marker} password"));
            let saved = format!(r#"time="secret" level=warning msg="{code}""#);
            assert_eq!(OutputEvent::from_log(&saved), raw);
        }
        for forged in [r#"msg="DNS-secret""#, r#"msg="TCP" extra="secret""#] {
            let event = OutputEvent::from_log(&format!("level=error {forged}"));
            assert_eq!((event.level(), event.code()), ("error", "KERNEL_OUTPUT"));
        }
    }

    #[test]
    fn captured_lines_contribute_only_allowlisted_categories() {
        for (line, level, code) in [
            (
                r#"time="secret" level=error msg="[DNS] https://token@test.invalid""#,
                "error",
                "DNS",
            ),
            ("WARN [TCP] password=secret", "warning", "TCP"),
            ("level=secret arbitrary input", "info", "KERNEL_OUTPUT"),
            (
                "level=fatal Parse config error: secret",
                "fatal",
                "CONFIG_REJECTED",
            ),
            (
                "ERROR listen secret: address already in use",
                "error",
                "LISTENER_BUSY",
            ),
        ] {
            let event = OutputEvent::classify(line);
            assert_eq!((event.level(), event.code()), (level, code));
            assert!(!format!("{event:?}").contains("secret"));
        }
    }
}
