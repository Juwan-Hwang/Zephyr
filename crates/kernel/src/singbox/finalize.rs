//! Only this boundary releases the final managed bytes to the isolated checker.
mod delivery;
mod transfer;
use super::{
    listeners::Listener,
    native::{inspect_resources, Section},
    paths::{PathIssue, Paths, Selection},
    providers::plan::{FetchPolicy, ProviderManifest},
    routes::{RouteIssue, RouteSpan},
    rules::{BoundRules, RuleKey},
    selection::{Graph, VerifiedSelection},
};
use crate::{
    control::{Fact, Mode, RuntimeFacts},
    managed::TunPlan,
    render::{DiagKind, Severity},
    BuildFeatures, Impact, ImpactCode, RenderReport, SourceRef,
};
use serde_json::Value;
use std::{collections::BTreeMap, sync::Arc};
pub use transfer::BundledSelections;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuditIssue {
    Path(PathIssue),
    Provider(super::ProviderNode, ImpactCode),
    Route(RouteIssue),
    Listener(ImpactCode),
    Dns(ImpactCode),
    UnboundResource,
    Translation,
}

/// Contains secrets. No Debug, serialization or mutable views. The build and
/// attached files travel with the bytes, which still require target self-check.
pub struct AuditedConfig {
    delivery: delivery::Delivery,
    audit: Arc<Audit>,
}

struct Audit {
    source_revision: [u8; 32],
    build: BuildFeatures,
    modes: super::fallback::ModePolicy,
    expected: RuntimeFacts,
    private_tun: Option<TunPlan>,
    controller_port: u16,
    remember: bool,
    profile_id: String,
    fake_ip_database: Option<String>,
    pool: Option<[u8; 5]>,
    files: BTreeMap<String, Arc<[u8]>>,
    providers: ProviderManifest,
    manifest: BTreeMap<RuleKey, (FetchPolicy, String)>,
    report: RenderReport,
    paths: Paths,
    graph: Graph,
    routes: Vec<RouteSpan>,
    listeners: Vec<Listener>,
}

impl AuditedConfig {
    /// The exact injected YAML before conversion, independent of the
    /// original profile revision and any rotated delivery credentials.
    #[must_use]
    pub fn source_revision(&self) -> [u8; 32] {
        self.audit.source_revision
    }

    /// Borrow the actual credentials from this delivery, including any
    /// rotation. Never reconstruct them from a prior profile or preview.
    #[must_use]
    pub fn host(&self) -> Option<super::post::Host<'_>> {
        Some(super::post::Host {
            profile_id: self.profile_id(),
            controller_port: self.audit.controller_port,
            secret: self.delivery.secret()?,
        })
    }

    /// Only meaningful on an authenticated readback from the exact process
    /// and generation. The source preview comparison has weaker semantics.
    #[must_use]
    pub fn confirms_initial_groups(&self, body: &[u8]) -> bool {
        self.audit.graph.confirms_initial_groups(body)
    }

    /// Probe inputs only. Neither a successful check nor a controller
    /// secret rotation confirms any of these values at runtime.
    #[must_use]
    pub fn expected_facts(&self) -> RuntimeFacts {
        self.audit.expected
    }

    /// The elevated host must independently verify the exact delivery and
    /// build. An ordinary launch must still use `loopback_bindings`.
    #[must_use]
    pub fn private_tun(&self) -> Option<&TunPlan> {
        self.audit.private_tun.as_ref()
    }

    /// Compare an authenticated, same-run source readback to the audited
    /// defaults without creating any authority to restore selections.
    #[must_use]
    pub fn compare_selectors(&self, body: &[u8]) -> Option<super::selection::SelectorComparison> {
        self.audit.graph.compare(body)
    }

    /// Only for authenticated reads from this exact managed generation.
    /// Verify the entire group sample before tracing the chosen paths against
    /// the accepted delivery, including nested choices and provider origins.
    pub fn read_selections(&self, body: &[u8]) -> Result<Vec<VerifiedSelection>, PathIssue> {
        self.audit.graph.read_selections(body, false)
    }

    /// A rollback image restores the delivered defaults. Never use it to
    /// represent a later manual change, even when the new path is valid.
    pub fn delivered_selections(&self, body: &[u8]) -> Result<Vec<VerifiedSelection>, PathIssue> {
        self.audit.graph.read_selections(body, true)
    }

    /// Record the complete set of controller choices from this generation.
    /// Callers must bind the readback to the confirmed running instance.
    pub fn record_selections(
        &self,
        choices: &[Selection<'_>],
    ) -> Result<Vec<VerifiedSelection>, PathIssue> {
        self.audit.graph.record(choices)
    }

    /// Output component only. Compare build, permissions, profile, launch
    /// arguments, choices and dependency contents separately. Never use
    /// this value as evidence of a successful check of delivered bytes.
    #[must_use]
    pub const fn effective_output(&self) -> [u8; 32] {
        self.delivery.effective
    }

    /// A new generation still needs its own validation and delivery receipt.
    pub fn rotate_controller(&self, secret: &str) -> Result<Self, AuditIssue> {
        Ok(Self {
            delivery: self.delivery.rotate(secret)?,
            audit: Arc::clone(&self.audit),
        })
    }

    #[must_use]
    pub fn remember_selections(&self) -> bool {
        self.audit.remember
    }

    #[must_use]
    pub fn modes(&self) -> super::fallback::ModePolicy {
        self.audit.modes
    }

    #[must_use]
    pub fn build(&self) -> &BuildFeatures {
        &self.audit.build
    }

    #[must_use]
    pub fn profile_id(&self) -> &str {
        &self.audit.profile_id
    }

    /// A host-generated basename, never a path from the subscription. Only
    /// launch may attach this database to an externally checked workspace.
    #[must_use]
    pub fn fake_ip_database(&self) -> Option<&str> {
        self.audit.fake_ip_database.as_deref()
    }

    /// Effective IPv4 allocator start (network byte order) and prefix length,
    /// including an allocator with persistence explicitly disabled.
    #[must_use]
    pub fn fake_ip_pool(&self) -> Option<[u8; 5]> {
        self.audit.pool
    }

    #[must_use]
    pub fn bytes(&self) -> &[u8] {
        &self.delivery.bytes
    }

    #[must_use]
    pub fn files(&self) -> &BTreeMap<String, Arc<[u8]>> {
        &self.audit.files
    }

    #[must_use]
    pub fn providers(&self) -> &ProviderManifest {
        &self.audit.providers
    }

    #[must_use]
    pub fn manifest(&self) -> &BTreeMap<RuleKey, (FetchPolicy, String)> {
        &self.audit.manifest
    }

    #[must_use]
    pub fn report(&self) -> &RenderReport {
        &self.audit.report
    }

    #[must_use]
    pub fn paths(&self) -> &Paths {
        &self.audit.paths
    }

    #[must_use]
    pub fn routes(&self) -> &[RouteSpan] {
        &self.audit.routes
    }

    #[must_use]
    pub fn listeners(&self) -> &[Listener] {
        &self.audit.listeners
    }
}

impl BoundRules {
    // Expanded indices are local to the translator. Resolve them before
    // consuming the snapshot, including failures before Paths exists.
    fn path_issue(&self, issue: PathIssue) -> AuditIssue {
        if let PathIssue::Proxy(index, code) = issue {
            if let Some(node) = self.managed.0.expansion.origins.get(&index) {
                return AuditIssue::Provider(*node, code);
            }
        }
        AuditIssue::Path(issue)
    }

    fn restore_defaults(
        &mut self,
        paths: &Paths,
        selections: &[Selection<'_>],
    ) -> Result<(), AuditIssue> {
        if paths.restore.is_empty() {
            return Ok(());
        }
        let mut pending = BTreeMap::new();
        for &index in &paths.restore {
            let pair = selections.get(index).ok_or(AuditIssue::Translation)?;
            pending.insert(pair.group, pair.member);
        }
        let output = &mut self.managed.0.output;
        for item in output
            .get_mut("outbounds")
            .and_then(Value::as_array_mut)
            .ok_or(AuditIssue::Translation)?
        {
            let tag = item
                .get("tag")
                .and_then(Value::as_str)
                .ok_or(AuditIssue::Translation)?;
            if let Some(member) = pending.remove(tag) {
                item.as_object_mut()
                    .ok_or(AuditIssue::Translation)?
                    .insert("default".to_owned(), Value::from(member));
            }
        }
        if !pending.is_empty() {
            return Err(AuditIssue::Translation);
        }
        super::slots::validate_selectors(output)
            .map_err(|index| AuditIssue::Path(PathIssue::Selector(index)))
    }

    /// All checks run on the same frozen output. Count losses by source
    /// index, never by the number of diagnostics emitted for a node.
    pub fn finish(self, selections: &[VerifiedSelection]) -> Result<AuditedConfig, AuditIssue> {
        let pairs: Vec<_> = selections.iter().map(VerifiedSelection::pair).collect();
        self.finish_with(&pairs, |graph| graph.verify(&pairs, selections))
            .map(|(audit, ())| audit)
    }

    /// For a freshly selected profile only. Validate a remembered choice
    /// against the full source and delivery graph before its first use.
    pub fn finish_profile(
        self,
        remembered: Option<(Option<&str>, &str)>,
    ) -> Result<(AuditedConfig, Vec<VerifiedSelection>), AuditIssue> {
        let inferred;
        let choice = if let Some((saved_group, member)) = remembered {
            let group = if let Some(explicit) = saved_group {
                explicit
            } else {
                inferred = crate::mihomo::remembered_group(
                    &self.managed.0.source,
                    member,
                    self.managed.2.is_some(),
                )
                .ok_or(AuditIssue::Path(PathIssue::Selection(
                    0,
                    ImpactCode::SelectionLost,
                )))?
                .to_owned();
                &inferred
            };
            Some(Selection {
                group,
                member,
                origin: super::paths::SelectionOrigin::Remembered,
            })
        } else {
            None
        };
        let pairs = choice.as_slice();
        self.finish_with(pairs, |graph| graph.record(pairs))
    }

    /// For an authenticated local rollback image only. Rebuild the selected
    /// paths from the audited graph and withhold their receipts until even the
    /// rotated host fields reproduce the previous delivery byte for byte.
    pub fn replay(
        self,
        pairs: &[Selection<'_>],
        secret: &str,
        delivered: &[u8],
    ) -> Result<(AuditedConfig, Vec<VerifiedSelection>), AuditIssue> {
        let (template, choices) = self.finish_with(pairs, |graph| graph.record(pairs))?;
        let audit = template.rotate_controller(secret)?;
        if audit.bytes() != delivered {
            return Err(AuditIssue::Translation);
        }
        Ok((audit, choices))
    }

    fn finish_with<T>(
        mut self,
        pairs: &[Selection<'_>],
        verify: impl FnOnce(&Graph) -> Result<T, PathIssue>,
    ) -> Result<(AuditedConfig, T), AuditIssue> {
        let paths = self
            .audit_paths(pairs)
            .map_err(|issue| self.path_issue(issue))?;
        // Prove the translator preserved source defaults first. The only
        // permitted overrides are unique, audited selector/member pairs.
        // Apply them before the first connection, including on GLOBAL.
        self.restore_defaults(&paths, pairs)?;
        let graph = Graph::new(&self.managed).map_err(|issue| self.path_issue(issue))?;
        let verified = verify(&graph).map_err(|issue| self.path_issue(issue))?;
        let routes = self.audit_routes().map_err(AuditIssue::Route)?;
        let listeners = self.checked_listeners().map_err(AuditIssue::Listener)?;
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
        let secret = translation
            .source
            .get("secret")
            .and_then(serde_yaml::Value::as_str)
            .ok_or(AuditIssue::Translation)?;
        let fake_ip_database = super::post::fake_ip_database(&translation.source, &self.managed.1)
            .map_err(|_issue| AuditIssue::Translation)?;
        let expected_cache = fake_ip_database
            .as_deref()
            .map(|name| super::post::cache_settings(name, secret));
        if translation.output.pointer("/experimental/cache_file") != expected_cache.as_ref() {
            return Err(AuditIssue::UnboundResource);
        }
        let modes =
            super::fallback::ModePolicy::read(&translation.output).map_err(AuditIssue::Dns)?;
        let expected = RuntimeFacts {
            mode: Fact::Expected(Mode::parse(modes.initial()).ok_or(AuditIssue::Translation)?),
            endpoint: Fact::Expected(listeners.endpoint),
            tun_enabled: Fact::Expected(listeners.tun),
        };
        let delivery = delivery::Delivery::encode(&translation.output, secret)?;
        let private_tun = if listeners.tun
            && listeners.endpoint.is_none()
            && listeners.sockets.is_empty()
            && self.files.is_empty()
            && fake_ip_database.is_none()
            && translation.build.identity.kind == crate::KernelKind::SingBox
            && crate::KernelKind::SingBox.permits_private_tun(&delivery.bytes)
        {
            TunPlan::from_output(&translation.output, listeners.controller_port)
        } else {
            None
        };
        let audit = AuditedConfig {
            delivery,
            audit: Arc::new(Audit {
                private_tun,
                source_revision: translation.source_revision,
                build: translation.build,
                remember: super::post::remember(&translation.source)
                    .map_err(|_issue| AuditIssue::Translation)?,
                modes,
                expected,
                controller_port: listeners.controller_port,
                profile_id: self.managed.1,
                fake_ip_database,
                pool: super::dns::pool(&translation.source).map_err(AuditIssue::Dns)?,
                files: self.files,
                providers: translation.providers,
                manifest: self.manifest,
                report,
                paths,
                graph,
                routes,
                listeners: listeners.sockets,
            }),
        };
        Ok((audit, verified))
    }
}
