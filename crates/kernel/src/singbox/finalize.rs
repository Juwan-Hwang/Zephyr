//! Only this boundary releases the final managed bytes to the isolated checker.
use super::{
    listeners::Listener,
    native::{inspect_resources, Section},
    paths::{PathIssue, Paths, Selection},
    routes::{RouteIssue, RouteSpan},
    rules::{BoundRules, RuleKey},
};
use crate::{
    render::{DiagKind, Severity},
    BuildFeatures, Impact, ImpactCode, RenderReport, SourceRef,
};
use serde_json::Value;
use std::{collections::BTreeMap, sync::Arc, time::Duration};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuditIssue {
    Path(PathIssue),
    Route(RouteIssue),
    Listener(ImpactCode),
    Dns(ImpactCode),
    UnboundResource,
    Translation,
}

/// Contains secrets. No Debug, serialization or mutable views. The build and
/// attached files travel with the bytes, which still require target self-check.
pub struct AuditedConfig {
    build: BuildFeatures,
    modes: super::fallback::ModePolicy,
    remember: bool,
    profile_id: String,
    bytes: Vec<u8>,
    files: BTreeMap<String, Arc<[u8]>>,
    manifest: BTreeMap<RuleKey, (Duration, String)>,
    report: RenderReport,
    paths: Paths,
    routes: Vec<RouteSpan>,
    listeners: Vec<Listener>,
}

impl AuditedConfig {
    #[must_use]
    pub const fn remember_selections(&self) -> bool {
        self.remember
    }

    #[must_use]
    pub const fn modes(&self) -> super::fallback::ModePolicy {
        self.modes
    }

    #[must_use]
    pub const fn build(&self) -> &BuildFeatures {
        &self.build
    }

    #[must_use]
    pub fn profile_id(&self) -> &str {
        &self.profile_id
    }

    #[must_use]
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    #[must_use]
    pub const fn files(&self) -> &BTreeMap<String, Arc<[u8]>> {
        &self.files
    }

    #[must_use]
    pub const fn manifest(&self) -> &BTreeMap<RuleKey, (Duration, String)> {
        &self.manifest
    }

    #[must_use]
    pub const fn report(&self) -> &RenderReport {
        &self.report
    }

    #[must_use]
    pub const fn paths(&self) -> &Paths {
        &self.paths
    }

    #[must_use]
    pub fn routes(&self) -> &[RouteSpan] {
        &self.routes
    }

    #[must_use]
    pub fn listeners(&self) -> &[Listener] {
        &self.listeners
    }
}

impl BoundRules {
    /// All checks run on the same frozen output. Count losses by source
    /// index, never by the number of diagnostics emitted for a node.
    pub fn finish(self, selections: &[Selection<'_>]) -> Result<AuditedConfig, AuditIssue> {
        let paths = self.audit_paths(selections).map_err(AuditIssue::Path)?;
        let routes = self.audit_routes().map_err(AuditIssue::Route)?;
        let listeners = self.audit_listeners().map_err(AuditIssue::Listener)?;
        self.audit_dns().map_err(AuditIssue::Dns)?;
        let translation = self.managed.0;
        let mut report = translation.report;
        // Only relax errors that correspond one-to-one to known unsupported
        // proxies that the final graph and all policy audits could omit.
        let mut unsupported = translation.unsupported.len();
        for diagnostic in &mut report.diagnostics {
            if diagnostic.severity == Severity::Error {
                if diagnostic.kind != DiagKind::Unsupported || diagnostic.location != "proxy" {
                    return Err(AuditIssue::Translation);
                }
                unsupported = unsupported.checked_sub(1).ok_or(AuditIssue::Translation)?;
                diagnostic.severity = Severity::Warning;
            }
        }
        if unsupported != 0 {
            return Err(AuditIssue::Translation);
        }
        for key in ["outbounds", "endpoints"] {
            for item in translation
                .output
                .get(key)
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                inspect_resources(item, Section::Outbound)
                    .map_err(|_issue| AuditIssue::UnboundResource)?;
            }
        }
        for (index, target) in paths.proxies.iter().enumerate() {
            if target.is_none() != translation.unsupported.contains(&index) {
                return Err(AuditIssue::Translation);
            }
            if target.is_none() {
                report.impacts.push(Impact {
                    code: ImpactCode::UnsupportedNodeDropped,
                    source: SourceRef::Proxy {
                        index,
                        name: String::new(),
                    },
                    object: "proxy".to_owned(),
                    original_behavior: "configured".to_owned(),
                    target_behavior: "unavailable".to_owned(),
                    blocked: false,
                    repair: Some("choose_compatible_kernel".to_owned()),
                });
            }
        }
        let bytes =
            serde_json::to_vec(&translation.output).map_err(|_error| AuditIssue::Translation)?;
        Ok(AuditedConfig {
            build: translation.build,
            remember: super::post::remember(&translation.source)
                .map_err(|_issue| AuditIssue::Translation)?,
            modes: super::fallback::ModePolicy::read(&translation.output)
                .map_err(AuditIssue::Dns)?,
            profile_id: self.managed.1,
            bytes,
            files: self.files,
            manifest: self.manifest,
            report,
            paths,
            routes,
            listeners,
        })
    }
}
