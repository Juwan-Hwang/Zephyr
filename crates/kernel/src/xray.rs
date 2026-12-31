//! Xray is an on-demand, unprivileged extension. The version banner is
//! evidence of the target platform only. RPCs require live observations.
#[cfg(feature = "xray")]
pub mod control;
#[cfg(feature = "xray")]
pub mod groups;
#[cfg(feature = "xray")]
pub mod render;
#[cfg(feature = "xray")]
mod routes;

use crate::{BuildFeatures, BuildIdentity, KernelKind, KernelVersion, Platform, ProbeSpec};

/// Platform ceiling only. No installation grants live write authority.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BalancerAccess {
    RequiresRuntimeVerification,
    NoPrivateTransport,
}

impl BalancerAccess {
    #[must_use]
    pub const fn for_platform(platform: Platform) -> Self {
        match platform {
            Platform::Linux | Platform::MacOs => Self::RequiresRuntimeVerification,
            Platform::Windows => Self::NoPrivateTransport,
        }
    }
}

pub(crate) const PROBE: ProbeSpec = ProbeSpec {
    version_args: &["version"],
    check_args: &["run", "-test", "-c", "config.json"],
    run_args: &["run", "-c", "config.json"],
    filename: "config.json",
    minimal: br#"{"log":{"loglevel":"none"},"outbounds":[{"tag":"deny","protocol":"blackhole"}]}"#,
    parse: parse_features,
};

fn parse_features(stdout: &str, expected: &BuildIdentity, arch: &str) -> Option<BuildFeatures> {
    if expected.kind != KernelKind::Xray {
        return None;
    }
    let banner = stdout.lines().next()?.strip_prefix("Xray ")?;
    let (token, rest) = banner.split_once(' ')?;
    if KernelVersion::parse_token(token).ok()?.version != expected.version.version {
        return None;
    }
    let system = match expected.platform {
        Platform::Linux => "linux",
        Platform::MacOs => "darwin",
        Platform::Windows => "windows",
    };
    let cpu = match arch {
        "aarch64" => "arm64",
        "x86_64" => "amd64",
        _ => return None,
    };
    let (_, go) = rest.rsplit_once(" (go")?;
    let (compiler, target) = go.strip_suffix(')')?.split_once(' ')?;
    if compiler.is_empty() || target != format!("{system}/{cpu}") {
        return None;
    }
    Some(BuildFeatures {
        identity: expected.clone(),
        advertised: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::extension::pinned_plan_for;

    #[test]
    fn private_control_is_never_an_installed_capability() {
        assert_eq!(
            BalancerAccess::for_platform(Platform::Windows),
            BalancerAccess::NoPrivateTransport
        );
        for platform in [Platform::Linux, Platform::MacOs] {
            assert_eq!(
                BalancerAccess::for_platform(platform),
                BalancerAccess::RequiresRuntimeVerification
            );
        }
    }

    #[test]
    fn pinned_desktop_builds_have_complete_members_and_no_implicit_rpc_grants(
    ) -> Result<(), Box<dyn std::error::Error>> {
        for (platform, go_os) in [
            (Platform::Linux, "linux"),
            (Platform::MacOs, "darwin"),
            (Platform::Windows, "windows"),
        ] {
            for (arch, go_arch) in [("aarch64", "arm64"), ("x86_64", "amd64")] {
                let plan = pinned_plan_for(KernelKind::Xray, go_os, arch)?;
                let windows = platform == Platform::Windows;
                let executable = if windows { "xray.exe" } else { "xray" };
                assert_eq!(plan.install_name, executable);
                assert_eq!(plan.member.as_deref(), Some(executable));
                assert_eq!(plan.version.version.to_string(), "26.12.22");
                assert!(plan.url.as_str().starts_with(
                    "https://github.com/XTLS/Xray-core/releases/download/v26.12.22/Xray-"
                ));
                assert_eq!(plan.files.len(), if windows { 6 } else { 4 });
                for name in ["geoip.dat", "geosite.dat", "LICENSE"] {
                    assert!(plan.files.contains_key(name));
                }
                assert_eq!(plan.files.contains_key("wintun.dll"), windows);
                assert_eq!(plan.files.contains_key("LICENSE-Wintun"), windows);
                let identity = BuildIdentity::new(
                    KernelKind::Xray,
                    plan.version,
                    platform,
                    plan.files
                        .get(executable)
                        .ok_or("executable digest")?
                        .as_str(),
                    plan.expected_sha256.as_str(),
                )
                .ok_or("identity")?;
                let banner = format!("Xray 26.12.22 (Xray, Penetrates Everything.) cb0b20e (go1.27.5 {go_os}/{go_arch})");
                let observed = (PROBE.parse)(&banner, &identity, arch).ok_or("wrong platform")?;
                assert!(observed.advertised.is_none());
                assert!(
                    (PROBE.parse)(&banner.replace("26.12.22", "26.12.21"), &identity, arch)
                        .is_none()
                );
                assert!((PROBE.parse)(&banner.replace(go_arch, "386"), &identity, arch).is_none());
                assert!(
                    (PROBE.parse)(&banner.replace("Xray ", "Other "), &identity, arch).is_none()
                );
            }
        }
        Ok(())
    }
}
