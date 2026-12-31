//! Facts advertised by a particular sing-box binary. These are build features,
//! not observations of a running controller or validation of a user's profile.

#[cfg(feature = "singbox")]
pub mod comparison;
#[cfg(feature = "singbox")]
mod dns;
mod document;
#[cfg(feature = "singbox")]
pub(crate) use document::parse as checked_document;
#[cfg(feature = "singbox")]
mod domains;
#[cfg(feature = "singbox")]
mod fallback;
#[cfg(feature = "singbox")]
pub(crate) mod federation;
#[cfg(feature = "singbox")]
pub use fallback::ModePolicy;
#[cfg(feature = "singbox")]
mod finalize;
#[cfg(feature = "singbox")]
pub use finalize::{AuditIssue, AuditedConfig, BundledSelections};
#[cfg(feature = "singbox")]
mod guards;
#[cfg(feature = "singbox")]
pub mod listeners;
mod native;
pub(crate) fn private_tun(bytes: &[u8]) -> bool {
    native::private_tun(bytes).is_some()
}
mod outbound;
#[cfg(feature = "singbox")]
pub mod paths;
#[cfg(feature = "singbox")]
pub mod post;
#[cfg(feature = "singbox")]
mod providers;
#[cfg(feature = "singbox")]
pub use providers::{
    plan::{
        FetchPolicy, ProviderFormat, ProviderKey, ProviderManifest, ProviderPlan, ProviderRef,
        ProviderSource, RuleBehavior,
    },
    ProviderNode,
};
#[cfg(feature = "singbox")]
pub mod render;
#[cfg(feature = "singbox")]
pub mod routes;
#[cfg(feature = "singbox")]
pub mod rules;
#[cfg(feature = "singbox")]
pub(crate) mod selection;
mod slots;
#[cfg(feature = "singbox")]
pub mod speed;
pub use native::{NativeConfig, NativeEffects, NativeIssue, NativeTransport};
pub use outbound::{NativeOutbound, NativeTrust, OutboundIssue};
pub use slots::translate_with_native;

use crate::{BuildFeatures, Feature, ProbeSpec};
use crate::{BuildIdentity, KernelKind, KernelVersion, Platform};

/// Static ceiling for an audited managed configuration. Native documents
/// grant no controller authority, even when they include a private API.
#[cfg(feature = "singbox")]
impl AuditedConfig {
    #[must_use]
    pub fn static_caps(&self) -> crate::KernelCaps {
        managed_caps(self.build().identity.platform)
    }
}

#[cfg(feature = "singbox")]
const fn managed_caps(platform: Platform) -> crate::KernelCaps {
    use crate::{
        ConfigFormat, ControlDialect, GeoData, GroupKind, KernelCaps, LogFormat, ReloadKind,
        RulesView,
    };
    KernelCaps {
        kind: KernelKind::SingBox,
        config_format: ConfigFormat::Json,
        control: ControlDialect::ClashSingBox,
        reload: match platform {
            Platform::Linux | Platform::MacOs => ReloadKind::Signal,
            Platform::Windows => ReloadKind::Restart,
        },
        reload_is_disruptive: true,
        runtime_mode_switch: true,
        runtime_tun_toggle: false,
        configs_reports_listeners: false,
        configs_reports_tun: false,
        group_kinds: &[GroupKind::Select, GroupKind::UrlTest],
        proxy_providers_api: false,
        provider_healthcheck: false,
        rules_view: RulesView::Canonical,
        dns_query_api: true,
        delay_accepts_http_url: false,
        geodata: GeoData::RuleSetSrs,
        log_format: LogFormat::SingBox,
        tunnels: true,
        diagnostic_listener: true,
        unified_delay: false,
        unsupported_proxy_types: &[],
    }
}

#[cfg(all(test, feature = "singbox"))]
#[test]
fn managed_controller_is_never_a_listener_or_tun_authority() {
    use crate::{ControlDialect, ReloadKind, RulesView};
    for platform in [Platform::Linux, Platform::MacOs, Platform::Windows] {
        let caps = managed_caps(platform);
        assert_eq!(caps.kind, KernelKind::SingBox);
        assert_eq!(caps.control, ControlDialect::ClashSingBox);
        assert_eq!(caps.rules_view, RulesView::Canonical);
        assert_eq!(
            caps.reload == ReloadKind::Signal,
            platform != Platform::Windows
        );
        assert!(caps.reload_is_disruptive);
        assert!(
            !caps.runtime_tun_toggle
                && !caps.configs_reports_tun
                && !caps.configs_reports_listeners
        );
        assert!(!caps.proxy_providers_api && !caps.provider_healthcheck);
    }
}

pub(crate) const PROBE: ProbeSpec = ProbeSpec {
    version_args: &["version"],
    check_args: &["check", "-c", "config.json"],
    run_args: &["run", "-c", "config.json"],
    filename: "config.json",
    minimal: b"{}",
    parse: parse_features,
};

/// Require the exact release (including build metadata) and Go target.
/// Never retain raw version output or unrecognised tags in diagnostics.
fn parse_features(stdout: &str, expected: &BuildIdentity, arch: &str) -> Option<BuildFeatures> {
    if expected.kind != KernelKind::SingBox {
        return None;
    }
    let mut lines = stdout.lines();
    let version = lines.next()?.strip_prefix("sing-box version ")?;
    if KernelVersion::parse_token(version).ok()?.version != expected.version.version {
        return None;
    }
    let os = match expected.platform {
        Platform::Linux => "linux",
        Platform::MacOs => "darwin",
        Platform::Windows => "windows",
    };
    let cpu = match arch {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        _ => return None,
    };
    let target = format!("{os}/{cpu}");
    let mut matched_target = false;
    let mut advertised = None;
    for line in lines {
        if let Some(env) = line.strip_prefix("Environment: ") {
            if matched_target || env.split_ascii_whitespace().last()? != target {
                return None;
            }
            matched_target = true;
        } else if let Some(tags) = line.strip_prefix("Tags:") {
            if advertised.is_some() {
                return None;
            }
            let known = [
                ("with_clash_api", Feature::ClashApi),
                ("with_naive_outbound", Feature::NaiveOutbound),
                ("with_quic", Feature::Quic),
                ("with_wireguard", Feature::WireGuard),
                ("with_utls", Feature::Utls),
                ("with_gvisor", Feature::Gvisor),
            ];
            advertised = Some(
                known
                    .into_iter()
                    .filter_map(|(name, feature)| {
                        tags.split(',')
                            .any(|tag| tag.trim() == name)
                            .then_some(feature)
                    })
                    .collect(),
            );
        } else if line.starts_with("sing-box version ") {
            return None;
        }
    }
    matched_target.then(|| BuildFeatures {
        identity: expected.clone(),
        advertised,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::error::Error;

    const HEADER: &str = "sing-box version 1.14.10\n\nEnvironment: go1.26.12 linux/arm64\n";

    fn identity() -> Result<BuildIdentity, Box<dyn Error>> {
        BuildIdentity::new(
            KernelKind::SingBox,
            KernelVersion::parse_token("v1.14.10")?,
            Platform::Linux,
            "a".repeat(64),
            "b".repeat(64),
        )
        .ok_or_else(|| "invalid test digest".into())
    }

    #[test]
    fn version_features_are_exact_and_allowlisted() -> Result<(), Box<dyn Error>> {
        let pin = identity()?;
        let parse = |text: &str| (PROBE.parse)(text, &pin, "aarch64");
        let observed = parse(&format!(
            "{HEADER}Tags: with_quic,with_naive_outbound,without_clash_api,secret\n"
        ))
        .ok_or("missing facts")?;
        assert_eq!(
            observed.advertised,
            Some(vec![Feature::NaiveOutbound, Feature::Quic])
        );
        assert!(!serde_json::to_string(&observed)?.contains("secret"));
        assert_eq!(parse(HEADER).ok_or("unknown tags")?.advertised, None);
        assert_eq!(
            parse(&format!("{HEADER}Tags:"))
                .ok_or("empty tags")?
                .advertised,
            Some(vec![])
        );
        Ok(())
    }

    #[test]
    fn rejects_ambiguous_or_mismatched_executables() -> Result<(), Box<dyn Error>> {
        let pin = identity()?;
        for output in [
            HEADER.replace("sing-box", "mihomo"),
            HEADER.replace("1.14.10", "1.14.10+other"),
            HEADER.replace("1.14.10", "1.14.9"),
            HEADER.replace("linux", "windows"),
            HEADER.replace("arm64", "amd64"),
            format!("{HEADER}Tags: with_quic\nTags: with_clash_api"),
            format!("{HEADER}{HEADER}"),
            "sing-box version 1.14.10".to_owned(),
        ] {
            assert!((PROBE.parse)(&output, &pin, "aarch64").is_none());
        }
        Ok(())
    }
}
