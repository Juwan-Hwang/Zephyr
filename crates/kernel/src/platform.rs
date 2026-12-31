//! The desktop operating systems Zephyr ships on.

use serde::{Deserialize, Serialize};

/// A desktop platform. Capabilities, reload strategies and release assets
/// depend on it, so it is passed explicitly instead of read from `cfg!` deep
/// inside adapters; that keeps every platform's answer testable on any host.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Platform {
    Windows,
    MacOs,
    Linux,
}

impl Platform {
    /// The platform this binary was built for. Other Unix targets are treated
    /// as Linux, which is what the desktop crate already does for them.
    #[must_use]
    pub const fn current() -> Self {
        if cfg!(target_os = "windows") {
            Self::Windows
        } else if cfg!(target_os = "macos") {
            Self::MacOs
        } else {
            Self::Linux
        }
    }

    /// Whether executables carry the `.exe` extension.
    #[must_use]
    pub const fn uses_exe_suffix(self) -> bool {
        matches!(self, Self::Windows)
    }
}
