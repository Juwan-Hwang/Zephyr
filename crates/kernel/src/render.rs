//! Rendering: the canonical config in, the file a kernel reads out.
//!
//! Every launch and reload passes through [`crate::Kernel::render`] before the
//! config is handed to the kernel. Mihomo preserves plain configs byte for byte,
//! derives a checked projection for safe extensions, and blocks uncertain loss.

use serde::Serialize;

use crate::canonical::NodeMapping;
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
pub enum Rendered {
    /// The kernel reads the canonical config unchanged.
    Identity { report: RenderReport },
    /// A policy checked, derived config. Deliberately does not implement Debug:
    /// these bytes can contain credentials.
    Derived {
        bytes: Vec<u8>,
        mapping: Vec<NodeMapping>,
        report: RenderReport,
    },
    /// Projection could not prove that policy and destinations are preserved.
    Blocked { report: RenderReport },
}

impl Rendered {
    #[must_use]
    pub const fn report(&self) -> &RenderReport {
        match self {
            Self::Identity { report } | Self::Derived { report, .. } | Self::Blocked { report } => {
                report
            }
        }
    }
}

/// What a render changed or would have to change.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RenderReport {
    pub diagnostics: Vec<KernelDiagnostic>,
    /// Source relationships and consequences, populated only on slow render paths.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub impacts: Vec<Impact>,
}

/// A stable reference into one canonical config revision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum SourceRef {
    Proxy { index: usize, name: String },
    Group { index: usize, name: String },
    Rule { index: usize },
    Section { name: String },
}

/// A structured consequence of rendering, independent of diagnostic wording.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Impact {
    pub code: ImpactCode,
    pub source: SourceRef,
    pub object: String,
    pub original_behavior: String,
    pub target_behavior: String,
    pub blocked: bool,
    pub repair: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ImpactCode {
    UnsupportedNodeDropped,
    DialerLost,
    SelectionLost,
    AmbiguousName,
    GroupLosesExit,
    RuleTargetLost,
    ImplicitDirect,
    RejectionWeakened,
    ProtectionLost,
    ResolverRedundancyLost,
    PathUnknown,
}

/// The finding a sing-box render adds when it rejects UDP before a MATCH
/// whose target only carries TCP. Hosts may show their own guidance for it.
pub const UDP_FALLBACK_REJECTED: &str = "UDP rejected before MATCH: UDP support could not be confirmed for every node the fallback can select. Use a fallback whose nodes are all confirmed to support UDP (udp: true enables it for SOCKS5, Shadowsocks, VMess, VLESS and Trojan)";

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
    Unknown,
    Repaired,
    Invalid,
    Approximated,
    FieldDropped,
    Renamed,
    Stripped,
    /// A structure the kernel cannot run was found and left for the kernel
    /// to reject (Phase 0) or would be stripped (later phases).
    Unsupported,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_impacts_do_not_change_existing_report_json() -> serde_json::Result<()> {
        let report = RenderReport::default();
        assert_eq!(
            serde_json::to_value(report)?,
            serde_json::json!({"diagnostics": []})
        );
        Ok(())
    }

    #[test]
    fn impact_keeps_stable_source_and_code_fields() -> serde_json::Result<()> {
        let impact = Impact {
            code: ImpactCode::RuleTargetLost,
            source: SourceRef::Rule { index: 3 },
            object: "proxy-group:Auto".to_owned(),
            original_behavior: "select Auto".to_owned(),
            target_behavior: "missing".to_owned(),
            blocked: true,
            repair: None,
        };
        assert_eq!(
            serde_json::to_value(impact)?,
            serde_json::json!({
                "code": "rule_target_lost",
                "source": {"rule": {"index": 3}},
                "object": "proxy-group:Auto",
                "originalBehavior": "select Auto",
                "targetBehavior": "missing",
                "blocked": true,
                "repair": null
            })
        );
        Ok(())
    }
}
