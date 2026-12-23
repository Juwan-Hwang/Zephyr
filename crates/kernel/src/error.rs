//! Error types.

use crate::kind::KernelKind;

/// Any failure the kernel layer reports.
#[derive(Debug, thiserror::Error)]
pub enum KernelError {
    #[error(transparent)]
    Version(#[from] VersionError),
    #[error(transparent)]
    Launch(#[from] LaunchError),
    #[error("{kind:?} does not support {capability}")]
    Unsupported {
        kind: KernelKind,
        capability: &'static str,
    },
}

impl KernelError {
    /// A stable code the frontend can pick a translated message by.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::Version(_) => "KERNEL_VERSION",
            Self::Launch(_) => "KERNEL_LAUNCH",
            Self::Unsupported { .. } => "KERNEL_UNSUPPORTED",
        }
    }
}

/// A kernel printed a version Zephyr cannot read.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum VersionError {
    #[error("unrecognized kernel version: {0:?}")]
    Unrecognized(String),
}

/// Building a kernel command line failed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LaunchError {
    /// A user-supplied argument would override a setting Zephyr controls
    /// (its working directory, config file, controller or secret).
    #[error("Argument '{0}' is not allowed for security reasons")]
    BlockedArgument(String),
    #[error("The managed config must be in the kernel home directory")]
    InvalidConfigPath,
}
