//! One offline conversion. Keep the result private until host policy, resources
//! and the routes from the canonical snapshot have all been checked.
use super::providers::plan::{ProviderManifest, Snapshot};
use super::{translate_with_native, NativeTrust, OutboundIssue};
use crate::{
    render::{DiagKind, KernelDiagnostic, Severity},
    BuildFeatures, Feature, KernelKind, RenderReport,
};
use serde_json::Value as Json;
use serde_yaml::Value as Yaml;
use sha2::{Digest as _, Sha256};
use std::collections::BTreeSet;
use submorph::{ConvertOptions, SingBoxVersion};

#[derive(Default)]
pub struct Providers {
    pub(super) snapshot: Option<Box<Snapshot>>,
    pub(super) rules: Vec<(String, String)>,
    pub(super) proxies: Vec<(String, Vec<u8>)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TranslationIssue {
    UnsupportedBuild,
    MissingFeature(Feature),
    InvalidSource,
    DnsEnhancedMode,
    Provider,
    ProviderSizeLimit(super::ProviderRef),
    GroupExpansionLimit(usize),
    AmbiguousMember(usize),
    RepeatedAutomaticMember(usize),
    GroupUdpPolicy(usize),
    AmbiguousName,
    Native(OutboundIssue),
    InvalidOutput,
}

impl From<OutboundIssue> for TranslationIssue {
    fn from(issue: OutboundIssue) -> Self {
        Self::Native(issue)
    }
}

/// Opaque intermediate. Contains secrets, no Debug, serialization or byte access.
pub struct Translation {
    pub(super) source_revision: [u8; 32],
    pub(super) source: Yaml,
    pub(super) build: BuildFeatures,
    pub(super) output: Json,
    pub(super) report: RenderReport,
    pub(super) speed_warnings: Option<super::speed::MemberWarnings>,
    pub(super) unsupported: BTreeSet<usize>,
    pub(super) providers: ProviderManifest,
    pub(super) rule_indices: std::collections::BTreeMap<String, usize>,
    pub(super) expansion: super::providers::Expansion,
    /// Position of the inserted UDP guard in `source.rules`. Audit findings
    /// after it are reported in the user's own numbering.
    pub(super) udp_guard: Option<usize>,
}

impl Translation {
    #[must_use]
    pub const fn report(&self) -> &RenderReport {
        &self.report
    }

    #[must_use]
    pub fn outbound_count(&self) -> usize {
        self.output
            .get("outbounds")
            .and_then(Json::as_array)
            .map_or(0, Vec::len)
    }
}

fn options(build: &BuildFeatures) -> Result<ConvertOptions, TranslationIssue> {
    if build.identity.kind != KernelKind::SingBox || build.advertised.is_none() {
        return Err(TranslationIssue::UnsupportedBuild);
    }
    let mut opts = ConvertOptions::default();
    opts.add_defaults = false;
    opts.sing_box_version = match build.identity.version.line() {
        (1, 12) => SingBoxVersion::V1_12,
        (1, 13) => SingBoxVersion::V1_13,
        (1, 14) => SingBoxVersion::V1_14,
        _ => return Err(TranslationIssue::UnsupportedBuild),
    };
    Ok(opts)
}

// Do not let submorph repair a name collision into an ambiguous mapping.
fn check_names(source: &Yaml) -> Result<(), TranslationIssue> {
    // GLOBAL may be an explicit selector, never a proxy.
    let mut names: BTreeSet<_> = submorph::input::BUILTIN_POLICIES.iter().copied().collect();
    names.remove("GLOBAL");
    for section in ["proxies", "proxy-groups"] {
        if let Some(list) = source.get(section) {
            for node in list.as_sequence().ok_or(TranslationIssue::InvalidSource)? {
                let name = node
                    .get("name")
                    .and_then(Yaml::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .ok_or(TranslationIssue::InvalidSource)?;
                if (section == "proxies" && name == "GLOBAL") || !names.insert(name) {
                    if section == "proxies" {
                        let group = source
                            .get("proxy-groups")
                            .and_then(Yaml::as_sequence)
                            .and_then(|groups| {
                                groups.iter().position(|group| {
                                    group
                                        .get("proxies")
                                        .and_then(Yaml::as_sequence)
                                        .is_some_and(|members| {
                                            members.iter().any(|v| v.as_str() == Some(name))
                                        })
                                })
                            });
                        if let Some(index) = group {
                            return Err(TranslationIssue::AmbiguousMember(index));
                        }
                    }
                    return Err(TranslationIssue::AmbiguousName);
                }
            }
        }
    }
    Ok(())
}

// The subscription parser requires a node, group or provider. A local
// configuration can instead explicitly route or reject every connection.
// Use the same Clash decoder only for this shape, before attempting the
// normal parser. Never turn a parser failure into a direct connection.
fn parse_source(
    source: &Yaml,
    text: &str,
    opts: &submorph::ParseOptions,
) -> Result<(submorph::Config, submorph::Diagnostics), TranslationIssue> {
    use submorph::model::{Matcher, SourceFormat};
    let invalid = TranslationIssue::InvalidSource;
    let empty = ["proxies", "proxy-groups"].iter().all(|key| {
        source
            .get(*key)
            .is_none_or(|v| v.as_sequence().is_some_and(Vec::is_empty))
    }) && source
        .get("proxy-providers")
        .is_none_or(|v| v.as_mapping().is_some_and(serde_yaml::Mapping::is_empty));
    if !empty {
        return submorph::parse_bytes(text.as_bytes(), opts).map_err(|_error| invalid);
    }
    let rules = source
        .get("rules")
        .and_then(Yaml::as_sequence)
        .ok_or(invalid)?;
    if text.len() > opts.max_bytes || rules.is_empty() || source.get("sub-rules").is_some() {
        return Err(invalid);
    }
    let (document, warnings) =
        submorph::yaml::parse(text, opts.yaml_limits).map_err(|_error| invalid)?;
    let mut diagnostics = submorph::Diagnostics::default();
    let config =
        submorph::input::clash::from_value(document, SourceFormat::ClashYaml, &mut diagnostics);
    if !warnings.is_empty()
        || !config.proxies.is_empty()
        || !config.groups.is_empty()
        || !config.proxy_providers.is_empty()
        || config.rules.len() != rules.len()
        || !config
            .rules
            .last()
            .is_some_and(|rule| matches!(rule.matcher, Matcher::Match))
    {
        return Err(invalid);
    }
    let providers: BTreeSet<_> = config
        .rule_providers
        .iter()
        .map(|p| p.name.as_str())
        .collect();
    for (index, rule) in config.rules.iter().enumerate() {
        if !matches!(rule.target.as_str(), "DIRECT" | "REJECT" | "REJECT-DROP")
            || (matches!(rule.matcher, Matcher::Match)
                && (index + 1 != rules.len() || rule.raw.matches(',').count() != 1))
        {
            return Err(invalid);
        }
        let mut pending = vec![&rule.matcher];
        while let Some(condition) = pending.pop() {
            if let Matcher::And(items) | Matcher::Or(items) = condition {
                pending.extend(items);
            } else if let Matcher::Not(inner) = condition {
                pending.push(inner);
            } else if matches!(condition, Matcher::Other(..) | Matcher::SubRule(..))
                || matches!(condition, Matcher::RuleSet(name) if !providers.contains(name.as_str()))
            {
                return Err(invalid);
            }
        }
    }
    Ok((config, diagnostics))
}

pub(super) fn document(text: &str) -> Result<Yaml, TranslationIssue> {
    if text.len() > submorph::ParseOptions::default().max_bytes {
        return Err(TranslationIssue::InvalidSource);
    }
    let mut source: Yaml =
        serde_yaml::from_str(text).map_err(|_error| TranslationIssue::InvalidSource)?;
    source
        .apply_merge()
        .map_err(|_error| TranslationIssue::InvalidSource)?;
    if !source.is_mapping() {
        return Err(TranslationIssue::InvalidSource);
    }
    // The source accepts mixed case. Normalize once on the merged working
    // document, before provider planning, rendering, DNS and cache policy.
    if let Some(value) = source
        .get_mut("dns")
        .and_then(|dns| dns.get_mut("enhanced-mode"))
    {
        let Yaml::String(mode) = value else {
            return Err(TranslationIssue::DnsEnhancedMode);
        };
        mode.make_ascii_lowercase();
        if !matches!(mode.as_str(), "fake-ip" | "redir-host" | "normal") {
            return Err(TranslationIssue::DnsEnhancedMode);
        }
    }
    super::providers::normalize_fields(&mut source)?;
    Ok(source)
}

/// Caller supplies the observed features of the leased build. All parsing and
/// conversion happens on a disposable copy, without fetching any resources.
pub fn translate(
    text: &str,
    build: &BuildFeatures,
    providers: Providers,
    trust: NativeTrust,
) -> Result<Translation, TranslationIssue> {
    let opts = options(build)?;
    let source_revision = <[u8; 32]>::from(Sha256::digest(text.as_bytes()));
    let (mut source, manifest) = if let Some(snapshot) = providers.snapshot {
        if snapshot.revision != source_revision {
            return Err(TranslationIssue::Provider);
        }
        (snapshot.source, snapshot.manifest)
    } else {
        (document(text)?, ProviderManifest::new())
    };
    // Expansion can remove unreferenced external lists. Keep declaration
    // positions from before that pruning for the post-conversion batch.
    let rule_indices = source
        .get("rule-providers")
        .and_then(Yaml::as_mapping)
        .into_iter()
        .flat_map(serde_yaml::Mapping::keys)
        .enumerate()
        .filter_map(|(i, name)| Some((name.as_str()?.to_owned(), i)))
        .collect();
    super::rules::snapshot::expand(&mut source, providers.rules)?;
    let mut expansion = super::providers::expand(&mut source, providers.proxies)?;
    check_names(&source)?;
    expansion.normalize_members(&mut source)?;
    let mut guarded = None;
    let (output, report, speed_warnings, unsupported) = loop {
        let mut report = RenderReport::default();
        let mut speed_warnings = None;
        let mut unsupported = BTreeSet::new();
        let convert = |working: &Yaml| -> Result<Json, TranslationIssue> {
            let yaml =
                serde_yaml::to_string(working).map_err(|_error| TranslationIssue::InvalidSource)?;
            let (mut config, findings) = parse_source(working, &yaml, &opts.parse)?;
            if let Some(dns) = config.dns.as_mut().filter(|dns| dns.enable) {
                // The converter maps this to a global strategy, which would also
                // restrict application and proxy lookups. Scope it in apply_host.
                dns.ipv6 = None;
                // The pinned Mihomo does not enable AAAA synthesis just because
                // fake-ip-range6 is present. Preserve real AAAA on filter hits.
                dns.fake_ip_range6 = None;
                for (pattern, _) in &mut dns.nameserver_policy {
                    *pattern = super::dns::policy_members(pattern)
                        .map_err(|_lost| TranslationIssue::InvalidSource)?
                        .join(",");
                }
            }
            // submorph also writes the initial mode into route.final. With a
            // controller that terminal action survives a later switch to Rule.
            // Render Rule once and let the controller select the initial mode.
            let initial_mode = if config.general.external_controller.is_some() {
                config.general.mode.take()
            } else {
                None
            };
            let target = submorph::target_by_id(KernelKind::SingBox.id())
                .ok_or(TranslationIssue::UnsupportedBuild)?;
            let result = submorph::convert_config(&config, findings, target.as_ref(), &opts);
            let rejected: BTreeSet<_> = result
                .diagnostics
                .items
                .iter()
                .filter(|item| {
                    item.kind == submorph::Kind::Unsupported
                        && item.severity == submorph::Severity::Error
                })
                .map(|item| item.location.as_str())
                .collect();
            if !rejected.is_empty() {
                for (index, node) in working
                    .get("proxies")
                    .and_then(Yaml::as_sequence)
                    .into_iter()
                    .flatten()
                    .enumerate()
                {
                    let name = node
                        .get("name")
                        .and_then(Yaml::as_str)
                        .ok_or(TranslationIssue::InvalidSource)?;
                    if rejected.contains(submorph::diag::proxy_loc(name).as_str()) {
                        unsupported.insert(index);
                    }
                }
            }
            speed_warnings =
                super::speed::MemberWarnings::capture(working, &result.diagnostics.items);
            report.diagnostics = result.diagnostics.items.iter().map(diagnostic).collect();
            let mut output: Json = serde_json::from_str(&result.output)
                .map_err(|_error| TranslationIssue::InvalidOutput)?;
            if let Some(mode) = initial_mode {
                let default_mode = output
                    .pointer_mut("/experimental/clash_api/default_mode")
                    .ok_or(TranslationIssue::InvalidOutput)?;
                if default_mode.as_str() != Some("rule") {
                    return Err(TranslationIssue::InvalidOutput);
                }
                *default_mode = Json::String(mode.to_ascii_lowercase());
                if !mode.eq_ignore_ascii_case("rule") {
                    super::fallback::declare_rule(&mut output)
                        .ok_or(TranslationIssue::InvalidOutput)?;
                }
            }
            super::domains::expand_routes(&mut output);
            Ok(output)
        };
        // Avoid copying an entire subscription for the ordinary managed case.
        let mut output = if source
            .get("proxies")
            .and_then(Yaml::as_sequence)
            .is_some_and(|nodes| {
                nodes.iter().any(|node| {
                    node.get("type").and_then(Yaml::as_str).is_some_and(|kind| {
                        kind.eq_ignore_ascii_case(crate::canonical::NATIVE_TYPE)
                    })
                })
            }) {
            translate_with_native(source.clone(), trust, convert)?
        } else {
            let mut convert = convert;
            convert(&source)?
        };
        super::paths::bind_datagram_network(&source, &mut output);
        super::paths::bind_test_intervals(&mut output);
        check_features(&output, build)?;
        // Mihomo lets datagrams of a TCP-only MATCH fall back to a direct
        // connection. Instead of refusing the profile, reject UDP explicitly
        // right before MATCH and convert again, so the audits see the rule.
        if guarded.is_none() {
            if let Some(index) = super::fallback::udp_gap(&source, &output) {
                let rules = source
                    .get_mut("rules")
                    .and_then(Yaml::as_sequence_mut)
                    .ok_or(TranslationIssue::InvalidSource)?;
                rules.insert(index, Yaml::String(super::fallback::UDP_GUARD.to_owned()));
                guarded = Some(index);
                continue;
            }
        }
        if guarded.is_some() {
            report
                .diagnostics
                .push(super::fallback::udp_guard_diagnostic());
        }
        break (output, report, speed_warnings, unsupported);
    };
    let mut report = report;
    if !expansion.unused.is_empty() {
        report.diagnostics.push(KernelDiagnostic {
            severity: Severity::Info,
            kind: DiagKind::Stripped,
            location: "proxy-providers".to_owned(),
            message: "Unused providers omitted".to_owned(),
        });
    }
    Ok(Translation {
        source_revision,
        source,
        build: build.clone(),
        output,
        report,
        speed_warnings,
        unsupported,
        expansion,
        providers: manifest,
        rule_indices,
        udp_guard: guarded,
    })
}

fn check_features(output: &Json, build: &BuildFeatures) -> Result<(), TranslationIssue> {
    let features = build
        .advertised
        .as_ref()
        .ok_or(TranslationIssue::UnsupportedBuild)?;
    let require = |feature| {
        if features.contains(&feature) {
            Ok(())
        } else {
            Err(TranslationIssue::MissingFeature(feature))
        }
    };
    if output.pointer("/experimental/clash_api").is_some() {
        require(Feature::ClashApi)?;
    }
    if let Some(inbounds) = output.get("inbounds") {
        for inbound in inbounds.as_array().ok_or(TranslationIssue::InvalidOutput)? {
            if inbound.get("type").and_then(Json::as_str) == Some("tun")
                && matches!(
                    inbound.get("stack").and_then(Json::as_str),
                    Some("mixed" | "gvisor")
                )
            {
                require(Feature::Gvisor)?;
            }
        }
    }
    if let Some(servers) = output.pointer("/dns/servers") {
        for server in servers.as_array().ok_or(TranslationIssue::InvalidOutput)? {
            if matches!(
                server.get("type").and_then(Json::as_str),
                Some("quic" | "h3")
            ) {
                require(Feature::Quic)?;
            }
        }
    }
    for key in ["outbounds", "endpoints"] {
        let Some(items) = output.get(key) else {
            continue;
        };
        for item in items.as_array().ok_or(TranslationIssue::InvalidOutput)? {
            match item.get("type").and_then(Json::as_str) {
                Some("naive") => require(Feature::NaiveOutbound)?,
                Some("wireguard") => require(Feature::WireGuard)?,
                Some("tuic" | "hysteria" | "hysteria2") => require(Feature::Quic)?,
                _ => {}
            }
            if item.pointer("/transport/type").and_then(Json::as_str) == Some("quic") {
                require(Feature::Quic)?;
            }
            if item.pointer("/tls/utls/enabled").and_then(Json::as_bool) == Some(true) {
                require(Feature::Utls)?;
            }
        }
    }
    Ok(())
}

// The upstream location can embed entire rules, node credentials and URLs.
// Project only stable categories. No diagnostic text crosses this boundary.
fn diagnostic(item: &submorph::Diagnostic) -> KernelDiagnostic {
    let mut severity = match item.severity {
        submorph::Severity::Info => Severity::Info,
        submorph::Severity::Warning => Severity::Warning,
        submorph::Severity::Error => Severity::Error,
    };
    if item.location == "general"
        && item.kind == submorph::Kind::FieldDropped
        && severity == Severity::Warning
        && matches!(
            item.field.as_deref(),
            Some(
                "unified-delay"
                    | "tcp-concurrent"
                    | "keep-alive-interval"
                    | "keep-alive-idle"
                    | "find-process-mode"
            )
        )
    {
        severity = Severity::Info;
    }
    let kind = match item.kind {
        submorph::Kind::Repaired => DiagKind::Repaired,
        submorph::Kind::Invalid => DiagKind::Invalid,
        submorph::Kind::Approximated => DiagKind::Approximated,
        submorph::Kind::FieldDropped => DiagKind::FieldDropped,
        submorph::Kind::Renamed => DiagKind::Renamed,
        submorph::Kind::Unsupported => DiagKind::Unsupported,
        _ => DiagKind::Unknown,
    };
    let location = item
        .location
        .split_ascii_whitespace()
        .next()
        .filter(|s| {
            matches!(
                *s,
                "proxy"
                    | "group"
                    | "rule"
                    | "dns"
                    | "route"
                    | "listener"
                    | "tun"
                    | "proxy-provider"
                    | "rule-provider"
            )
        })
        .unwrap_or("config");
    // submorph reports an unsupported rule target as an error even for this
    // known, target-specific omission. Never relax the independent delivery
    // audits for a lost route, selector member or dialer.
    let pass_rule = match (location, kind, item.field.as_deref()) {
        ("rule", DiagKind::Unsupported, None) => item
            .message
            .starts_with("target PASS-RULE exists only in mihomo "),
        ("group", DiagKind::FieldDropped, Some("proxies")) => item
            .message
            .starts_with("member removed: PASS-RULE exists only in mihomo "),
        ("proxy", DiagKind::FieldDropped, Some("dialer-proxy")) => item
            .message
            .starts_with("removed: PASS-RULE exists only in mihomo "),
        _ => false,
    };
    if pass_rule {
        return KernelDiagnostic {
            severity: Severity::Warning,
            kind: DiagKind::FieldDropped,
            location: location.to_owned(),
            message: "translator.PassRuleMihomoOnly".to_owned(),
        };
    }
    KernelDiagnostic {
        severity,
        kind,
        location: location.to_owned(),
        message: format!("translator.{kind:?}"),
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::{BuildIdentity, KernelVersion, Platform};
    use serde_json::json;

    pub(in crate::singbox) fn build(version: &str) -> Result<BuildFeatures, TranslationIssue> {
        Ok(BuildFeatures {
            identity: BuildIdentity::new(
                KernelKind::SingBox,
                KernelVersion::parse_token(version)
                    .map_err(|_error| TranslationIssue::UnsupportedBuild)?,
                Platform::Linux,
                "a".repeat(64),
                "b".repeat(64),
            )
            .ok_or(TranslationIssue::UnsupportedBuild)?,
            advertised: Some(vec![Feature::ClashApi]),
        })
    }

    const NATIVE: &str = "base: &native\n  type: x-native\n  kernel: sing-box\n  outbound: {type: ssh, server: example.invalid, server_port: 22, user: demo, password: private}\nproxies: [{<<: *native, name: X}]\nproxy-groups: [{type: select, name: Choice, proxies: [X]}]\nrules: ['MATCH,Choice']\n";

    #[test]
    fn real_converter_keeps_the_approved_body_and_group() -> Result<(), TranslationIssue> {
        let features = build("1.14.10")?;
        assert_eq!(
            translate(
                NATIVE,
                &features,
                Providers::default(),
                NativeTrust::Unconfirmed
            )
            .err(),
            Some(TranslationIssue::Native(OutboundIssue::NeedsApproval))
        );
        let result = translate(
            NATIVE,
            &features,
            Providers::default(),
            NativeTrust::ApprovedSnapshot,
        )?;
        assert_eq!(
            result.output.pointer("/route/final"),
            Some(&json!("Choice"))
        );
        assert_eq!(
            result.output.pointer("/outbounds/0/outbounds"),
            Some(&json!(["X"]))
        );
        assert_eq!(
            result.output.pointer("/outbounds/1"),
            Some(
                &json!({"tag":"X", "type":"ssh", "server":"example.invalid", "server_port":22, "user":"demo", "password":"private"})
            )
        );
        assert!(!result.output.to_string().contains("zephyr-native-slot"));
        assert!(!format!("{:?}", result.report()).contains("private"));
        Ok(())
    }

    #[test]
    fn refuses_ambiguous_references_unknown_builds_and_missing_features(
    ) -> Result<(), TranslationIssue> {
        let run = |text: &str, features: &BuildFeatures| {
            translate(
                text,
                features,
                Providers::default(),
                NativeTrust::ApprovedSnapshot,
            )
            .err()
        };
        for version in ["1.11.99", "1.15.0", "2.0"] {
            assert_eq!(
                run(NATIVE, &build(version)?),
                Some(TranslationIssue::UnsupportedBuild)
            );
        }
        let mut features = build("1.12.0")?;
        assert_eq!(
            run(&NATIVE.replace("name: Choice", "name: X"), &features),
            Some(TranslationIssue::AmbiguousName)
        );
        features.advertised = None;
        assert_eq!(
            run(NATIVE, &features),
            Some(TranslationIssue::UnsupportedBuild)
        );
        features.advertised = Some(vec![]);
        assert_eq!(
            run(
                &format!("{NATIVE}external-controller: 127.0.0.1:9090\n"),
                &features
            ),
            Some(TranslationIssue::MissingFeature(Feature::ClashApi))
        );
        Ok(())
    }

    #[test]
    fn explicit_node_free_policy_preserves_listeners_dns_and_rejections(
    ) -> Result<(), TranslationIssue> {
        let features = build("1.14.10")?;
        let run = |source: &str| {
            translate(
                source,
                &features,
                Providers::default(),
                NativeTrust::Unconfirmed,
            )
        };
        let simple = run("rules: ['MATCH,DIRECT']")?;
        assert_eq!(
            simple.output.pointer("/route/final"),
            Some(&json!("DIRECT"))
        );
        assert!(simple.source.get("proxy-groups").is_none());
        let source = "mixed-port: 17890\nmode: rule\nproxies: []\nproxy-groups: []\ndns: {enable: true, nameserver: ['https://127.0.0.1/dns-query']}\nrules: ['DOMAIN,block.invalid,REJECT', 'MATCH,DIRECT']";
        let result = run(source)?;
        assert_eq!(
            result.output.pointer("/inbounds/0/listen_port"),
            Some(&json!(17890))
        );
        assert_eq!(
            result.output.pointer("/route/final"),
            Some(&json!("DIRECT"))
        );
        assert!(result
            .output
            .pointer("/dns/servers")
            .and_then(Json::as_array)
            .is_some_and(|servers| servers
                .iter()
                .any(|v| v.get("type") == Some(&json!("https")))));
        assert_eq!(
            result
                .output
                .pointer("/route/rules")
                .and_then(Json::as_array)
                .and_then(|r| r.last()),
            Some(&json!({"domain":["block.invalid","block.invalid."],"action":"reject"}))
        );
        let rejected = run("rules: ['MATCH,REJECT']")?;
        assert!(rejected.output.pointer("/route/final").is_none());
        assert_eq!(
            rejected
                .output
                .pointer("/route/rules")
                .and_then(Json::as_array)
                .and_then(|r| r.last()),
            Some(&json!({"action":"reject"}))
        );
        for bad in [
            "rules: ['MATCH,missing']",
            "rules: ['DOMAIN,private.invalid,unknown','MATCH,DIRECT']",
            "rules: ['RULE-SET,absent,REJECT', 'MATCH,DIRECT']",
            "rules: ['AND,((RULE-SET,missing),(NETWORK,UDP)),REJECT','MATCH,DIRECT']",
            "rules: ['DOMAIN,x,REJECT']",
            "rules: ['MATCH,DIRECT,unexpected']",
            "rules: []",
            "proxies: [{name: broken}]\nrules: ['MATCH,DIRECT']",
        ] {
            assert_eq!(run(bad).err(), Some(TranslationIssue::InvalidSource));
        }
        Ok(())
    }

    #[test]
    fn slot_prefix_and_complete_source_identifiers_are_preserved() -> Result<(), TranslationIssue> {
        let name = "zephyr-native-slot-0.invalid";
        let source = format!("proxies: [{{name: {name}, type: x-native, kernel: sing-box, outbound: {{type: http, server: a.invalid, server_port: 8080, username: zephyr-native-slot-fixture, headers: {{X-Notes: 'literal zephyr-native-slot-1.invalid'}}}}}}]\nrules: ['MATCH,{name}']");
        let result = translate(
            &source,
            &build("1.14.10")?,
            Providers::default(),
            NativeTrust::ApprovedSnapshot,
        )?;
        assert_eq!(result.output.pointer("/route/final"), Some(&json!(name)));
        assert_eq!(
            result.output.pointer("/outbounds/0"),
            Some(
                &json!({"tag":name,"type":"http","server":"a.invalid","server_port":8080,"username":"zephyr-native-slot-fixture","headers":{"X-Notes":"literal zephyr-native-slot-1.invalid"}})
            )
        );
        assert!(!result
            .output
            .to_string()
            .contains("zephyr-native-slot-2.invalid"));
        Ok(())
    }

    #[test]
    fn quic_evidence_covers_transports_and_resolvers() -> Result<(), TranslationIssue> {
        let tcp = build("1.14.10")?;
        let mut quic = tcp.clone();
        quic.advertised = Some(vec![Feature::ClashApi, Feature::Quic]);
        let run = |text: &str, features: &BuildFeatures| {
            translate(
                text,
                features,
                Providers::default(),
                NativeTrust::ApprovedSnapshot,
            )
        };
        let node = "proxies: [{name: n, type: x-native, kernel: sing-box, outbound: {type: vmess, server: 127.0.0.1, server_port: 443, transport: {type: quic}}}]\nrules: ['MATCH,n']";
        let dns = |address: &str| {
            format!("dns: {{enable: true, nameserver: ['{address}']}}\nrules: ['MATCH,DIRECT']")
        };
        for source in [
            node.to_owned(),
            dns("quic://127.0.0.1:853"),
            dns("h3://127.0.0.1:443/dns-query"),
        ] {
            assert_eq!(
                run(&source, &tcp).err(),
                Some(TranslationIssue::MissingFeature(Feature::Quic))
            );
            run(&source, &quic)?;
        }
        run(&node.replace(", transport: {type: quic}", ""), &tcp)?;
        run(&dns("https://127.0.0.1/dns-query"), &tcp)?;
        Ok(())
    }

    #[test]
    fn pass_rule_is_a_target_specific_omission() -> Result<(), TranslationIssue> {
        let source = "proxies: [{name: A, type: http, server: 192.0.2.1, port: 80, dialer-proxy: PASS-RULE}]\nproxy-groups: [{name: G, type: select, proxies: [A, PASS-RULE]}]\nrules: ['DOMAIN,example.invalid,PASS-RULE','MATCH,G']";
        let run = |text: &str| {
            translate(
                text,
                &build("1.14.10")?,
                Providers::default(),
                NativeTrust::Unconfirmed,
            )
        };
        let result = run(source)?;
        assert!(!result.output.to_string().contains("PASS-RULE"));
        assert_eq!(result.output.pointer("/route/final"), Some(&json!("G")));
        for location in ["group", "proxy", "rule"] {
            assert!(result
                .report
                .diagnostics
                .iter()
                .any(|item| item.location == location
                    && item.severity == Severity::Warning
                    && item.message == "translator.PassRuleMihomoOnly"));
        }
        assert!(!result
            .report
            .diagnostics
            .iter()
            .any(|d| d.severity == Severity::Error));
        assert_eq!(
            run(&source.replace("PASS-RULE]", "missing]")).err(),
            Some(TranslationIssue::Provider)
        );
        Ok(())
    }

    #[test]
    fn findings_never_copy_raw_rules_or_arbitrary_field_names() {
        let mut d = submorph::Diagnostics::default();
        d.warn(
            submorph::Kind::FieldDropped,
            "rule #3 (secret)",
            Some("secret"),
            "secret",
        );
        d.error(
            submorph::Kind::Unsupported,
            "rule #4 (secret,PASS-RULE)",
            None,
            "target secret does not exist",
        );
        for item in &d.items {
            let safe = diagnostic(item);
            assert_eq!(safe.location, "rule");
            if item.kind == submorph::Kind::Unsupported {
                assert_eq!(safe.severity, Severity::Error);
                assert_eq!(safe.kind, DiagKind::Unsupported);
            }
            assert!(!format!("{safe:?}").contains("secret"));
        }
    }
}
