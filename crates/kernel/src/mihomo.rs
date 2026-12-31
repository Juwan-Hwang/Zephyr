//! The mihomo adapter.

mod choices;
mod dependencies;
pub use choices::Choices;
pub use dependencies::{rollback_files, rollback_rule_files_valid};
pub use listeners::{private_tun_listeners, rollback_listeners, RollbackPorts};
pub mod dist;
mod launch;
mod listeners;
mod pool;
pub(crate) mod speed;
pub use pool::FakePool;
pub use speed::SpeedTest;

use crate::adapter::KernelAdapter;
use crate::caps::{
    ConfigFormat, ControlDialect, GeoData, GroupKind, KernelCaps, LogFormat, ReloadKind, RulesView,
};
use crate::descriptor::{KernelDescriptor, License};
use crate::error::VersionError;
use crate::exit::ExitClass;
use crate::kind::{Flavor, KernelKind};
use crate::platform::Platform;
use crate::reload::ReloadPlan;
use crate::render::{RenderInput, RenderReport, Rendered};
use crate::version::KernelVersion;
use crate::{KernelPaths, LaunchError, LaunchMode, LaunchSpec};
use std::path::Path;

/// Only for a newly spawned process. In v1.19.35 hub/executor.ApplyConfig
/// binds listeners before provider loading and calls updateUpdater only after
/// tunnel.OnRunning. Both updater fields start at zero. A value from an older
/// generation can persist on reload, so this cannot prove a reload.
#[must_use]
pub fn initial_routes_loaded(configs: &serde_json::Value) -> bool {
    configs
        .get("geo-update-interval")
        .and_then(serde_json::Value::as_i64)
        .is_some_and(|n| n != 0)
        || configs
            .get("geo-auto-update")
            .and_then(serde_json::Value::as_bool)
            == Some(true)
}

/// Resolve sources before their consumers for rollback inspections only.
/// A top-down merge loses keys inherited by the first source when the next
/// source spells out a conflicting value. Never serialize this inspection
/// tree as a replacement for the delivered policy.
fn rollback_document(bytes: &[u8]) -> Option<serde_yaml::Value> {
    use serde_yaml::Value;
    fn resolve(value: &mut Value, depth: usize) -> Option<()> {
        if depth > 128 {
            return None;
        }
        match value {
            Value::Mapping(map) => {
                for child in map.values_mut() {
                    resolve(child, depth + 1)?;
                }
                if map.contains_key("<<") {
                    value.apply_merge().ok()?;
                }
            }
            Value::Sequence(items) => {
                for child in items {
                    resolve(child, depth + 1)?;
                }
            }
            Value::Tagged(_) => return None,
            Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => {}
        }
        Some(())
    }
    let mut document = serde_yaml::from_slice(bytes).ok()?;
    resolve(&mut document, 0)?;
    Some(document)
}

/// Resolve the mode from an accepted profile, before preference injection.
/// A missing field has a default. A malformed or unknown value does not.
#[must_use]
pub fn profile_mode(text: &str) -> Option<crate::control::Mode> {
    let document = serde_yaml::from_str::<serde_yaml::Value>(text).ok()?;
    configured_mode(document.as_mapping()?)
}

pub(crate) fn configured_mode(root: &serde_yaml::Mapping) -> Option<crate::control::Mode> {
    use crate::control::Mode;
    match zephyr_core::config::sanitizer::merged_mapping_get(root, "mode", 0) {
        Some(value) => Mode::parse(value.as_str()?),
        None => Some(Mode::Rule),
    }
}

/// The mihomo kernel (`MetaCubeX/mihomo`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Mihomo {
    pub flavor: Flavor,
}

/// Static facts about mihomo.
pub const DESCRIPTOR: KernelDescriptor = KernelDescriptor {
    kind: KernelKind::Mihomo,
    display_name: "Mihomo",
    // `mihomo` is the name the Lite builds and early versions installed.
    binary_names: &["zephyr-mihomo", "mihomo"],
    windows_binary_names: &["zephyr-mihomo.exe", "mihomo.exe"],
    log_prefix: "zephyr-mihomo-",
    blocked_args: &[
        // Go's flag parser accepts both spellings for each option.
        "-d",
        "--d",
        "-directory",
        "--directory",
        "-f",
        "--f",
        "-config",
        "--config",
        "-ext-ctl",
        "--ext-ctl",
        "-external-controller",
        "--external-controller",
        "-ext-ctl-tls",
        "--ext-ctl-tls",
        "-ext-ctl-unix",
        "--ext-ctl-unix",
        "-ext-ctl-pipe",
        "--ext-ctl-pipe",
        "-ext-ctl-routing-mark",
        "--ext-ctl-routing-mark",
        "-ext-ui",
        "--ext-ui",
        "-secret",
        "--secret",
    ],
    version_args: &["-v"],
    cache_files: &["cache.db"],
    license: License::Gpl3,
    source_repo: "MetaCubeX/mihomo",
};

const RELEASE_GROUP_KINDS: &[GroupKind] = &[
    GroupKind::Select,
    GroupKind::UrlTest,
    GroupKind::Fallback,
    GroupKind::LoadBalance,
];

/// Node types in the canonical config that mihomo release builds cannot run.
///
/// A deny-list, not an allow-list: mihomo keeps adding node types, and an
/// allow-list that lags behind would strip nodes mihomo runs fine, breaking
/// the guarantee that mihomo sees the canonical config unchanged.
const RELEASE_UNSUPPORTED_PROXY_TYPES: &[&str] = &["naive", "x-native"];

/// Alpha builds run `naive`; kernel-native escape hatches never run on mihomo.
const ALPHA_UNSUPPORTED_PROXY_TYPES: &[&str] = &["x-native"];

/// The version token from `mihomo -v` output, exactly as printed
/// (`Mihomo Meta v1.19.35 linux/arm64 ...` → `v1.19.35`). This is the text the
/// UI shows and the updater compares, so its behaviour must not change: it
/// takes everything from the first `v` to the next space, or the trimmed
/// output when there is no `v`.
#[must_use]
pub fn version_text(stdout: &str) -> String {
    let trimmed = stdout.trim();
    trimmed.find('v').map_or_else(
        || trimmed.to_owned(),
        |v_idx| {
            let after_v = trimmed.get(v_idx..).unwrap_or_default();
            after_v
                .split_once(' ')
                .map_or(after_v, |(token, _)| token)
                .to_owned()
        },
    )
}

/// Whether a core log shows the cache database was locked or corrupt, which
/// is worth deleting `cache.db` and starting once more for.
#[must_use]
pub fn is_cache_lock_log(log: &str) -> bool {
    log.contains("database is locked")
        || log.contains("cache.db")
        || log.contains("unable to open database")
        || log.contains("database disk image is malformed")
}

impl Mihomo {
    /// Baseline for the pinned release. Both relay and smart groups fail its
    /// native configuration check. No process or version probe is needed.
    #[must_use]
    pub const fn static_caps(&self) -> KernelCaps {
        KernelCaps {
            kind: KernelKind::Mihomo,
            config_format: ConfigFormat::Yaml,
            control: ControlDialect::ClashMihomo,
            reload: ReloadKind::ApiReplace,
            reload_is_disruptive: false,
            runtime_mode_switch: true,
            runtime_tun_toggle: true,
            configs_reports_listeners: true,
            configs_reports_tun: true,
            group_kinds: RELEASE_GROUP_KINDS,
            proxy_providers_api: true,
            provider_healthcheck: true,
            rules_view: RulesView::Native,
            dns_query_api: true,
            delay_accepts_http_url: true,
            geodata: GeoData::DatMmdb,
            log_format: LogFormat::Mihomo,
            tunnels: true,
            diagnostic_listener: true,
            unified_delay: true,
            unsupported_proxy_types: self.unsupported_proxy_types(),
        }
    }
}

impl KernelAdapter for Mihomo {
    const KIND: KernelKind = KernelKind::Mihomo;
    const DESCRIPTOR: &'static KernelDescriptor = &DESCRIPTOR;

    fn caps(&self, _version: &KernelVersion, _platform: Platform) -> KernelCaps {
        self.static_caps()
    }

    fn parse_version(&self, stdout: &str) -> Result<KernelVersion, VersionError> {
        KernelVersion::parse_token(&version_text(stdout))
    }

    fn classify_exit(&self, log_tail: &str) -> ExitClass {
        if is_cache_lock_log(log_tail) {
            ExitClass::CacheLocked
        } else {
            ExitClass::Unknown
        }
    }

    fn dialect(&self) -> ControlDialect {
        ControlDialect::ClashMihomo
    }

    /// Preserve plain YAML byte for byte and project extensions only when
    /// dependency analysis can prove the resulting policy remains equivalent.
    fn render(&self, input: &RenderInput<'_>) -> Rendered {
        match self.project(input.canonical, None) {
            crate::canonical::Projection::Identity => Rendered::Identity {
                report: RenderReport::default(),
            },
            crate::canonical::Projection::Derived {
                bytes,
                mapping,
                report,
            } => Rendered::Derived {
                bytes,
                mapping,
                report,
            },
            crate::canonical::Projection::Blocked { report } => Rendered::Blocked { report },
        }
    }

    fn paths(&self, exe: &Path, home: &Path) -> KernelPaths {
        launch::paths(exe, home)
    }

    fn launch(
        &self,
        paths: &KernelPaths,
        mode: LaunchMode<'_>,
        custom: &[String],
    ) -> Result<LaunchSpec, LaunchError> {
        launch::spec(paths, mode, custom)
    }

    fn reload_plan(&self, _platform: Platform) -> ReloadPlan {
        ReloadPlan::ApiReplace
    }
}

impl Mihomo {
    /// Canonical node types this build cannot run.
    #[must_use]
    pub const fn unsupported_proxy_types(self) -> &'static [&'static str] {
        match self.flavor {
            Flavor::Release => RELEASE_UNSUPPORTED_PROXY_TYPES,
            Flavor::Alpha => ALPHA_UNSUPPORTED_PROXY_TYPES,
        }
    }
}

/// A node-only memory is usable only in a single source selector. Never
/// infer intent from a synthetic GLOBAL, a diagnostic group or a default
/// chosen by a translator after it dropped another group.
pub(crate) fn remembered_group<'a>(
    source: &'a serde_yaml::Value,
    member: &str,
    diagnostic: bool,
) -> Option<&'a str> {
    let mut found = None;
    for entry in source.get("proxy-groups")?.as_sequence()? {
        let name = entry.get("name")?.as_str()?;
        if (diagnostic && name == speed::GROUP) || entry.get("type")?.as_str()? != "select" {
            continue;
        }
        for item in entry.get("proxies")?.as_sequence()? {
            if item.as_str()? == member && found.replace(name).is_some() {
                return None;
            }
        }
    }
    found
}

/// Resolve a fresh profile against its declared manual selectors. Global
/// requires an explicit route before the old process is retired.
#[must_use]
pub fn profile_selectors(
    source: &serde_yaml::Value,
    diagnostic: bool,
    saved: Option<(Option<&str>, &str)>,
) -> Option<std::collections::BTreeMap<String, String>> {
    let mut pins = std::collections::BTreeMap::new();
    let global = configured_mode(source.as_mapping()?)? == crate::control::Mode::Global;
    let requested = match saved {
        Some((group, node)) => Some((
            group.or_else(|| remembered_group(source, node, diagnostic))?,
            node,
        )),
        None => None,
    };
    let mut wanted = requested.filter(|(group, _)| !global || *group != "GLOBAL");
    let target = if global {
        let (group, node) = requested?;
        Some(if group == "GLOBAL" { node } else { group })
    } else {
        None
    };
    if let Some(groups) = source.get("proxy-groups") {
        for entry in groups.as_sequence()? {
            let name = entry.get("name")?.as_str()?;
            if (diagnostic && name == speed::GROUP) || entry.get("type")?.as_str()? != "select" {
                if global && name == "GLOBAL" {
                    return None;
                }
                continue;
            }
            let members = entry.get("proxies")?.as_sequence()?;
            let selected = if global && name == "GLOBAL" {
                target
            } else if wanted.is_some_and(|(group, _)| group == name) {
                wanted.take().map(|(_, node)| node)
            } else {
                None
            };
            let member = if let Some(node) = selected {
                if members
                    .iter()
                    .filter(|item| item.as_str() == Some(node))
                    .count()
                    != 1
                {
                    return None;
                }
                node
            } else {
                members.first()?.as_str()?
            };
            if pins.insert(name.to_owned(), member.to_owned()).is_some() {
                return None;
            }
        }
    }
    if let Some(route) = target {
        pins.insert("GLOBAL".into(), route.to_owned());
        if route != "DIRECT" && global_path(source, &pins).is_none() {
            return None;
        }
    }
    wanted.is_none().then_some(pins)
}

fn global_path<'a>(
    source: &'a serde_yaml::Value,
    pins: &'a std::collections::BTreeMap<String, String>,
) -> Option<()> {
    let nodes = source.get("proxies")?.as_sequence()?;
    let mut name = "GLOBAL";
    for _ in 0..64 {
        if matches!(name, "DIRECT" | "REJECT" | "PASS" | "COMPATIBLE") {
            return None;
        }
        if let Some(next) = pins.get(name) {
            name = next;
            continue;
        }
        let mut found = nodes
            .iter()
            .filter(|node| node.get("name").and_then(serde_yaml::Value::as_str) == Some(name));
        let node = found.next()?;
        let kind = node.get("type")?.as_str()?;
        // YAML uses ss/ssr; the controller reports Shadowsocks/ShadowsocksR.
        if found.next().is_some()
            || !(matches!(kind, "ss" | "ssr") || choices::remote_adapter(kind))
        {
            return None;
        }
        match node.get("dialer-proxy") {
            Some(dialer) => name = dialer.as_str()?,
            None => return Some(()),
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn global_never_inherits_implicit_direct() -> Result<(), serde_yaml::Error> {
        let doc = serde_yaml::from_str("mode: global\nproxies: [{name: aa, type: socks5}]\nproxy-groups: [{name: Pick, type: select, proxies: [DIRECT, aa]}]")?;
        let resolve = |saved| profile_selectors(&doc, false, saved);
        assert!(resolve(None).is_none());
        assert!(resolve(Some((Some("GLOBAL"), "Pick"))).is_none());
        assert!(resolve(Some((Some("GLOBAL"), "missing"))).is_none());
        let expected = Some(std::collections::BTreeMap::from([
            ("GLOBAL".into(), "Pick".into()),
            ("Pick".into(), "aa".into()),
        ]));
        for group in [None, Some("Pick")] {
            assert_eq!(resolve(Some((group, "aa"))), expected);
        }
        assert_eq!(
            resolve(Some((Some("GLOBAL"), "DIRECT"))),
            Some(std::collections::BTreeMap::from([
                ("GLOBAL".into(), "DIRECT".into()),
                ("Pick".into(), "DIRECT".into()),
            ]))
        );
        let explicit = serde_yaml::from_str("mode: global\nproxies: [{name: aa, type: socks5}]\nproxy-groups: [{name: GLOBAL, type: select, proxies: [DIRECT, Pick]}, {name: Pick, type: select, proxies: [DIRECT, aa]}]")?;
        assert_eq!(
            profile_selectors(&explicit, false, Some((Some("Pick"), "aa"))),
            expected
        );
        Ok(())
    }

    #[test]
    fn global_checks_the_adapter_and_its_dialer_before_retirement() -> Result<(), serde_yaml::Error>
    {
        for (adapter, valid) in [
            ("direct", false),
            ("reject", false),
            ("unknown", false),
            ("socks5, dialer-proxy: LocalOut", false),
            ("socks5, dialer-proxy: Pick", false),
            ("ss, dialer-proxy: Remote", true),
            ("ssr", true),
        ] {
            let source = format!("mode: global\nproxies: [{{name: LocalOut, type: direct}}, {{name: Remote, type: http}}, {{name: a, type: {adapter}}}]\nproxy-groups: [{{name: Pick, type: select, proxies: [a]}}]");
            let doc = serde_yaml::from_str(&source)?;
            assert_eq!(
                profile_selectors(&doc, false, Some((Some("Pick"), "a"))).is_some(),
                valid
            );
        }
        Ok(())
    }

    #[test]
    fn fresh_selectors_keep_order_and_reject_ambiguous_or_missing_pins(
    ) -> Result<(), serde_yaml::Error> {
        let doc = serde_yaml::from_str("proxy-groups: [{name: A, type: select, proxies: [x, y]}, {name: B, type: select, proxies: [z, y]}]")?;
        assert_eq!(
            profile_selectors(&doc, false, Some((Some("A"), "y"))),
            Some(std::collections::BTreeMap::from([
                ("A".into(), "y".into()),
                ("B".into(), "z".into())
            ]))
        );
        assert!(profile_selectors(&doc, false, Some((None, "z"))).is_some());
        for pin in [(None, "y"), (Some("A"), "z"), (Some("GLOBAL"), "x")] {
            assert!(profile_selectors(&doc, false, Some(pin)).is_none());
        }
        Ok(())
    }

    #[test]
    fn controller_and_bound_port_can_precede_initial_route_dispatch() {
        use serde_json::json;
        let loaded = |interval, enabled| {
            initial_routes_loaded(&json!({
                "mixed-port":7890, "mode":"rule", "geo-auto-update":enabled, "geo-update-interval":interval
            }))
        };
        for pending in [json!(null), json!(0), json!("24"), json!(false)] {
            assert!(!loaded(pending, false));
        }
        assert!(loaded(json!(24), false));
        assert!(loaded(json!(0), true));
    }

    #[test]
    fn version_text_keeps_the_printed_token() {
        assert_eq!(
            version_text("Mihomo Meta v1.19.35 linux arm64 with go1.24"),
            "v1.19.35"
        );
        assert_eq!(version_text("v1.18.0"), "v1.18.0");
        assert_eq!(version_text("1.18.0"), "1.18.0");
        assert_eq!(version_text("  \n"), "");
    }

    #[test]
    fn version_snapshots() {
        insta::assert_snapshot!(
            "parse_version_standard",
            version_text("Mihomo v1.18.0 abc123 linux/amd64")
        );
        insta::assert_snapshot!(
            "parse_version_alpha",
            version_text("mihomo v1.18.0-alpha.1 (linux amd64)")
        );
        insta::assert_snapshot!("parse_version_no_v_prefix", version_text("1.18.0"));
        insta::assert_snapshot!("parse_version_empty", version_text(""));
    }

    #[test]
    fn parse_version_reads_numbers() {
        let parsed = Mihomo::default().parse_version("Mihomo Meta v1.19.35 linux arm64");
        assert_eq!(parsed.map(|v| v.line()).ok(), Some((1, 19)));
    }

    #[test]
    fn cache_lock_detection_is_case_sensitive_and_specific() {
        let m = Mihomo::default();
        for log in [
            "database is locked",
            "error: cache.db corrupted",
            "unable to open database file",
            "database disk image is malformed",
        ] {
            assert_eq!(m.classify_exit(log), ExitClass::CacheLocked, "{log}");
        }
        for log in [
            "core started successfully",
            "listening on :9090",
            "",
            "Database is locked",
            "DATABASE IS LOCKED",
        ] {
            assert_eq!(m.classify_exit(log), ExitClass::Unknown, "{log}");
        }
    }

    #[test]
    fn binary_names_match_the_installed_and_legacy_files() {
        assert_eq!(
            DESCRIPTOR.primary_binary_name(Platform::Windows),
            "zephyr-mihomo.exe"
        );
        assert_eq!(
            DESCRIPTOR.primary_binary_name(Platform::Linux),
            "zephyr-mihomo"
        );
        assert_eq!(
            DESCRIPTOR.primary_binary_name(Platform::MacOs),
            "zephyr-mihomo"
        );
        assert!(DESCRIPTOR.is_binary_file("zephyr-mihomo.exe", Platform::Windows));
        assert!(DESCRIPTOR.is_binary_file("MIHOMO.EXE", Platform::Windows));
        assert!(!DESCRIPTOR.is_binary_file("verge-mihomo.exe", Platform::Windows));
        assert!(!DESCRIPTOR.is_binary_file("mihomo", Platform::Windows));
        assert!(!DESCRIPTOR.is_binary_file("taskkill.exe", Platform::Windows));
        assert!(DESCRIPTOR.is_binary_file("mihomo", Platform::Linux));
        assert!(!DESCRIPTOR.is_binary_file("Mihomo", Platform::Linux));
    }

    #[test]
    fn custom_args_filter_blocks_controlled_flags() {
        let filter = |args: &[&str]| {
            DESCRIPTOR.filter_custom_args(&args.iter().map(|&a| a.to_owned()).collect::<Vec<_>>())
        };
        for blocked in [
            "-d",
            "--directory",
            "-f",
            "--config",
            "--config=xxx",
            "-ext-ctl",
            "--external-controller",
            "--external-controller=0.0.0.0:9090",
            "--EXT-UI=dashboard",
            "-ext-ui",
            "-secret",
            "--secret",
            "--Config",
            "--SECRET=value",
        ] {
            assert!(filter(&[blocked]).is_err());
        }
        for &flag in DESCRIPTOR.blocked_args {
            assert!(filter(&[flag, "sensitive"]).is_err());
            let inline = format!("{flag}=sensitive");
            assert!(filter(&[&inline]).is_err_and(|e| !e.to_string().contains("sensitive")));
        }
        assert_eq!(
            filter(&["  -t  ", "--version", "", "   "]).ok(),
            Some(vec!["-t".to_owned(), "--version".to_owned()])
        );
        // Only `flag` or `flag=value` is blocked, not every word starting with it.
        assert_eq!(filter(&["-debug"]).ok(), Some(vec!["-debug".to_owned()]));
    }

    #[test]
    fn release_builds_do_not_run_naive_but_alpha_builds_do() -> Result<(), VersionError> {
        let v = KernelVersion::parse_token("v1.19.35")?;
        let release = Mihomo::default().caps(&v, Platform::Linux);
        let alpha = Mihomo {
            flavor: Flavor::Alpha,
        }
        .caps(&v, Platform::Linux);
        assert!(release.unsupported_proxy_types.contains(&"naive"));
        assert!(!alpha.unsupported_proxy_types.contains(&"naive"));
        assert!(alpha.unsupported_proxy_types.contains(&"x-native"));
        assert_eq!(release.reload, ReloadKind::ApiReplace);
        Ok(())
    }
}
