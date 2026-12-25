//! One offline conversion. Keep the result private until host policy, resources
//! and the routes from the canonical snapshot have all been checked.
use super::{translate_with_native, NativeTrust, OutboundIssue};
use crate::{
    render::{DiagKind, KernelDiagnostic, Severity},
    BuildFeatures, Feature, KernelKind, RenderReport,
};
use serde_json::Value as Json;
use serde_yaml::Value as Yaml;
use std::collections::BTreeSet;
use submorph::{ConvertOptions, SingBoxVersion};

#[derive(Default)]
pub struct Providers {
    pub rules: Vec<(String, String)>,
    pub proxies: Vec<(String, Vec<u8>)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TranslationIssue {
    UnsupportedBuild,
    MissingFeature(Feature),
    InvalidSource,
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
    pub(super) source: Yaml,
    pub(super) identity: crate::BuildIdentity,
    pub(super) output: Json,
    pub(super) report: RenderReport,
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

fn options(
    build: &BuildFeatures,
    providers: Providers,
) -> Result<ConvertOptions, TranslationIssue> {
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
    opts.provider_contents = providers.rules;
    opts.proxy_provider_contents = providers.proxies;
    Ok(opts)
}

// Do not let submorph repair a name collision into an ambiguous mapping.
fn check_names(source: &Yaml) -> Result<(), TranslationIssue> {
    let mut names = BTreeSet::from(["DIRECT", "REJECT", "REJECT-DROP", "PASS", "COMPATIBLE"]);
    for section in ["proxies", "proxy-groups"] {
        if let Some(list) = source.get(section) {
            for node in list.as_sequence().ok_or(TranslationIssue::InvalidSource)? {
                let name = node
                    .get("name")
                    .and_then(Yaml::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .ok_or(TranslationIssue::InvalidSource)?;
                if (section == "proxies" && name == "GLOBAL") || !names.insert(name) {
                    return Err(TranslationIssue::AmbiguousName);
                }
            }
        }
    }
    Ok(())
}

/// Caller supplies the observed features of the leased build. All parsing and
/// conversion happens on a disposable copy, without fetching any resources.
pub fn translate(
    text: &str,
    build: &BuildFeatures,
    providers: Providers,
    trust: NativeTrust,
) -> Result<Translation, TranslationIssue> {
    let opts = options(build, providers)?;
    let mut source: Yaml =
        serde_yaml::from_str(text).map_err(|_error| TranslationIssue::InvalidSource)?;
    source
        .apply_merge()
        .map_err(|_error| TranslationIssue::InvalidSource)?;
    if !source.is_mapping() {
        return Err(TranslationIssue::InvalidSource);
    }
    check_names(&source)?;
    let mut report = RenderReport::default();
    let convert = |working: &Yaml| -> Result<Json, TranslationIssue> {
        let yaml =
            serde_yaml::to_string(working).map_err(|_error| TranslationIssue::InvalidSource)?;
        let (mut config, mut findings) = submorph::parse_bytes(yaml.as_bytes(), &opts.parse)
            .map_err(|_error| TranslationIssue::InvalidSource)?;
        submorph::apply_provider_contents(&mut config, &opts, &mut findings);
        let target = submorph::target_by_id(KernelKind::SingBox.id())
            .ok_or(TranslationIssue::UnsupportedBuild)?;
        let result = submorph::convert_config(&config, findings, target.as_ref(), &opts);
        report.diagnostics = result.diagnostics.items.iter().map(diagnostic).collect();
        serde_json::from_str(&result.output).map_err(|_error| TranslationIssue::InvalidOutput)
    };
    // Avoid copying an entire subscription for the ordinary managed case.
    let output = if source
        .get("proxies")
        .and_then(Yaml::as_sequence)
        .is_some_and(|nodes| {
            nodes.iter().any(|node| {
                node.get("type")
                    .and_then(Yaml::as_str)
                    .is_some_and(|kind| kind.eq_ignore_ascii_case(crate::canonical::NATIVE_TYPE))
            })
        }) {
        translate_with_native(source.clone(), trust, convert)?
    } else {
        let mut convert = convert;
        convert(&source)?
    };
    check_features(&output, build)?;
    Ok(Translation {
        source,
        identity: build.identity.clone(),
        output,
        report,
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
    fn findings_never_copy_raw_rules_or_arbitrary_field_names() {
        let mut d = submorph::Diagnostics::default();
        d.warn(
            submorph::Kind::FieldDropped,
            "rule #3 (secret)",
            Some("secret"),
            "secret",
        );
        for item in &d.items {
            let safe = diagnostic(item);
            assert_eq!(safe.location, "rule");
            assert!(!format!("{safe:?}").contains("secret"));
        }
    }
}
