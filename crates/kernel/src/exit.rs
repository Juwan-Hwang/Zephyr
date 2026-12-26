//! Why a kernel exited, read from the tail of its log.

use serde::Serialize;

/// The class of a kernel exit. Adapters classify; the supervisor decides what
/// to do (for example check for contention and retry once on [`Self::CacheLocked`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum ExitClass {
    /// The kernel's cache database was locked or corrupt.
    CacheLocked,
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

impl OutputEvent {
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
        let code = if line.contains("address already in use") {
            "LISTENER_BUSY"
        } else if line.contains("permission denied") {
            "PERMISSION_DENIED"
        } else if line.contains("database is locked") {
            "CACHE_BUSY"
        } else if line.contains("Parse config error") || line.contains("decode config") {
            "CONFIG_REJECTED"
        } else if line.contains("[DNS]") {
            "DNS"
        } else if line.contains("[TCP]") {
            "TCP"
        } else if line.contains("[UDP]") {
            "UDP"
        } else if line.contains("[TUN]") {
            "TUN"
        } else {
            "KERNEL_OUTPUT"
        };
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
