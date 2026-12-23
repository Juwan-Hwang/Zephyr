//! Rendering: the canonical config in, the file a kernel reads out.
//!
//! Every launch and reload passes through [`crate::Kernel::render`] right
//! before the config is handed to the kernel. For mihomo the result is
//! [`Rendered::Identity`]: the kernel reads the canonical file itself, byte
//! for byte.

use serde::Serialize;

use crate::platform::Platform;

/// The canonical config as the caller has it.
#[derive(Debug, Clone, Copy)]
pub enum Canonical<'a> {
    Text(&'a str),
    Parsed(&'a serde_yaml::Value),
}

/// What a render needs besides the config itself.
#[derive(Debug, Clone, Copy)]
pub struct RenderInput<'a> {
    pub canonical: Canonical<'a>,
    pub platform: Platform,
}

/// The outcome of a render.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Rendered {
    /// The kernel reads the canonical config unchanged.
    Identity { report: RenderReport },
}

impl Rendered {
    #[must_use]
    pub const fn report(&self) -> &RenderReport {
        match self {
            Self::Identity { report } => report,
        }
    }
}

/// What a render changed or would have to change.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RenderReport {
    pub diagnostics: Vec<KernelDiagnostic>,
}

/// One finding of a render, located in the canonical config.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct KernelDiagnostic {
    pub severity: Severity,
    pub kind: DiagKind,
    /// `proxy "HK 01"`, `group "Auto"`, `rule #12`, `dns`.
    pub location: String,
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum Severity {
    Info,
    Warning,
    Error,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum DiagKind {
    /// A structure the kernel cannot run was found and left for the kernel
    /// to reject (Phase 0) or would be stripped (later phases).
    Unsupported,
}
