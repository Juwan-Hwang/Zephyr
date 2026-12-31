//! Isolated, offline conversion for an ordinary local Xray process. Preserve
//! the document and keep credentials and the control socket out of diagnostics.
mod menu;
mod paths;
pub(crate) mod profile;
use super::{
    control::Group,
    groups::{reject_outbound, Issue, Projection, Target},
    BalancerAccess,
};
use crate::{
    compat::{renderer_supports, Compatibility},
    BuildFeatures, KernelKind,
};
pub use menu::Menu;
pub use paths::StaticPaths;
pub use profile::profile_input;
use serde_json::{json, Value};
use serde_yaml::Value as Yaml;
use sha2::{Digest as _, Sha256};
use std::{collections::BTreeMap, net::IpAddr, path::Path};
use submorph::{
    model::{GroupKind, Protocol, Proxy, SourceFormat},
    Config, ConvertOptions, XrayVersion,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Failure {
    Build,
    Source,
    Host,
    Group(usize),
    Node(usize),
    Policy(Issue),
    Loss,
    Output,
}

/// Opaque until the host has rechecked both the build and the final bytes.
/// The socket path is supplied only by the desktop's per-process reservation.
pub struct Audited {
    build: BuildFeatures,
    bytes: Vec<u8>,
    controls: BTreeMap<usize, Group>,
    projection: Projection,
    menu: Menu,
    paths: std::sync::Arc<StaticPaths>,
    private_control: bool,
    source_revision: [u8; 32],
    ranges: Vec<(usize, usize)>,
    mixed: u16,
}

impl Audited {
    #[must_use]
    pub fn static_paths(&self) -> std::sync::Arc<StaticPaths> {
        std::sync::Arc::clone(&self.paths)
    }

    /// For the owning session only. Never include labels in diagnostics.
    #[must_use]
    pub const fn menu(&self) -> &Menu {
        &self.menu
    }

    #[must_use]
    pub const fn source_revision(&self) -> [u8; 32] {
        self.source_revision
    }

    /// Persist every static choice, including source defaults. Balancer
    /// overrides are runtime state and must never become static selections.
    #[must_use]
    pub fn choices(&self) -> BTreeMap<usize, usize> {
        use super::groups::Selection;
        self.projection
            .groups
            .iter()
            .enumerate()
            .filter_map(|(slot, choice)| match choice {
                Selection::Static { selected } => Some((slot, *selected)),
                Selection::Single | Selection::Balancer { .. } => None,
            })
            .collect()
    }

    /// The static ceiling does not attest live stats or balancer members.
    /// Static selections can only be changed through another preview.
    #[must_use]
    pub const fn static_caps(&self) -> crate::KernelCaps {
        use crate::{
            ConfigFormat, ControlDialect, GeoData, GroupKind, KernelCaps, LogFormat, ReloadKind,
            RulesView,
        };
        KernelCaps {
            kind: KernelKind::Xray,
            config_format: ConfigFormat::Json,
            control: if self.private_control {
                ControlDialect::LocalRpc
            } else {
                ControlDialect::None
            },
            reload: ReloadKind::Restart,
            reload_is_disruptive: true,
            runtime_mode_switch: false,
            runtime_tun_toggle: false,
            configs_reports_listeners: false,
            configs_reports_tun: false,
            group_kinds: &[GroupKind::LoadBalance],
            proxy_providers_api: false,
            provider_healthcheck: false,
            rules_view: RulesView::Canonical,
            dns_query_api: false,
            delay_accepts_http_url: false,
            geodata: GeoData::Dat,
            log_format: LogFormat::Disabled,
            tunnels: false,
            diagnostic_listener: false,
            unified_delay: false,
            unsupported_proxy_types: &[],
        }
    }

    #[must_use]
    pub const fn build(&self) -> &BuildFeatures {
        &self.build
    }
    #[must_use]
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }
    #[must_use]
    pub const fn mixed(&self) -> u16 {
        self.mixed
    }
    #[must_use]
    pub const fn controls(&self) -> &BTreeMap<usize, Group> {
        &self.controls
    }
    #[must_use]
    pub const fn projection(&self) -> &Projection {
        &self.projection
    }
    #[must_use]
    pub fn source_ranges(&self) -> &[(usize, usize)] {
        &self.ranges
    }
}

fn decode(text: &str, mixed: u16) -> Result<(Config, Yaml), Failure> {
    if text.len() > submorph::ParseOptions::default().max_bytes {
        return Err(Failure::Source);
    }
    let mut doc: Yaml = serde_yaml::from_str(text).map_err(|_error| Failure::Source)?;
    doc.apply_merge().map_err(|_error| Failure::Source)?;
    let root = doc.as_mapping().ok_or(Failure::Source)?;
    for (key, value) in root {
        let valid = match key.as_str() {
            Some("proxies" | "proxy-groups" | "rules") => value.is_sequence(),
            Some("mode") => value
                .as_str()
                .is_some_and(|s| s.eq_ignore_ascii_case("rule")),
            Some("mixed-port") => value.as_u64() == Some(u64::from(mixed)),
            Some("allow-lan") => value.as_bool() == Some(false),
            Some("log-level") => value.is_string(),
            _ => false,
        };
        if !valid {
            return Err(Failure::Host);
        }
    }
    // Do not run subscription repair here. It can remove invalid references
    // before we have a chance to reject an empty or ambiguous group.
    let working = serde_yaml::to_string(&doc).map_err(|_error| Failure::Source)?;
    let (document, warnings) = submorph::yaml::parse(&working, submorph::yaml::Limits::default())
        .map_err(|_error| Failure::Source)?;
    let mut diagnostics = submorph::Diagnostics::default();
    let mut config =
        submorph::input::clash::from_value(document, SourceFormat::ClashYaml, &mut diagnostics);
    let count = |key: &str| doc.get(key).and_then(Yaml::as_sequence).map_or(0, Vec::len);
    if !warnings.is_empty()
        || !diagnostics.items.is_empty()
        || config.rules.len() != count("rules")
        || config.proxies.len() != count("proxies")
        || config.groups.len() != count("proxy-groups")
    {
        return Err(Failure::Source);
    }
    for (i, group) in config.groups.iter().enumerate() {
        let supported = matches!(group.kind, GroupKind::Select)
            || matches!(&group.kind, GroupKind::LoadBalance {strategy:Some(s)} if s == "round-robin");
        if !supported
            || group.url.is_some()
            || group.interval.is_some()
            || group.lazy.is_some()
            || group.tolerance.is_some()
            || group.timeout.is_some()
        {
            return Err(Failure::Group(i));
        }
    }
    for (i, node) in config.proxies.iter().enumerate() {
        if !node.extra.is_empty()
            || node.dial.interface.is_some()
            || node.dial.routing_mark.is_some()
            || node.dial.ip_version.is_some()
            || node.server.parse::<IpAddr>().is_err()
            || node.tls.as_ref().is_some_and(|t| {
                t.client_cert.is_some()
                    || t.client_key.is_some()
                    || t.certificate.is_some()
                    || t.ech.is_some()
                    || t.insecure == Some(true)
            })
        {
            return Err(Failure::Node(i));
        }
    }
    config.general.mixed_port = Some(mixed);
    config.general.log_level = Some("silent".into());
    Ok((config, doc))
}

fn endpoint(proxy: &Proxy, emitted: &Value) -> bool {
    #[allow(
        clippy::wildcard_enum_match_arm,
        reason = "only audited outbound shapes may run"
    )]
    let protocol = match &proxy.protocol {
        Protocol::Socks5 { .. } => "socks",
        Protocol::Http { .. } => "http",
        Protocol::Shadowsocks { plugin: None, .. } => "shadowsocks",
        Protocol::Vless { .. } => "vless",
        Protocol::Vmess { .. } => "vmess",
        Protocol::Trojan { .. } => "trojan",
        _ => return false,
    };
    if emitted.get("protocol").and_then(Value::as_str) != Some(protocol)
        || emitted.pointer("/settings/address").and_then(Value::as_str)
            != Some(proxy.server.as_str())
        || emitted.pointer("/settings/port").and_then(Value::as_u64) != Some(u64::from(proxy.port))
    {
        return false;
    }
    let security = emitted
        .pointer("/streamSettings/security")
        .and_then(Value::as_str);
    let Some(tls) = proxy.tls.as_ref().filter(|t| t.enabled) else {
        return security.is_none();
    };
    if let Some(reality) = &tls.reality {
        return security == Some("reality")
            && tls.cert_fingerprint.is_none()
            && emitted
                .pointer("/streamSettings/realitySettings/serverName")
                .and_then(Value::as_str)
                == tls.sni.as_deref()
            && emitted
                .pointer("/streamSettings/realitySettings/publicKey")
                .and_then(Value::as_str)
                == Some(reality.public_key.as_str())
            && emitted
                .pointer("/streamSettings/realitySettings/shortId")
                .and_then(Value::as_str)
                .unwrap_or_default()
                == reality.short_id;
    }
    let pin = tls
        .cert_fingerprint
        .as_ref()
        .map(|s| s.replace(':', "").to_ascii_lowercase());
    security == Some("tls")
        && emitted
            .pointer("/streamSettings/tlsSettings/serverName")
            .and_then(Value::as_str)
            == tls.sni.as_deref()
        && emitted
            .pointer("/streamSettings/tlsSettings/allowInsecure")
            .is_none()
        && emitted
            .pointer("/streamSettings/tlsSettings/pinnedPeerCertSha256")
            .and_then(Value::as_str)
            == pin.as_deref()
}

fn localize(
    output: &mut Value,
    mixed: u16,
    socket: Option<&Path>,
    version: XrayVersion,
) -> Result<(), Failure> {
    let root = output.as_object_mut().ok_or(Failure::Output)?;
    if root.keys().any(|k| {
        !matches!(
            k.as_str(),
            "log" | "routing" | "inbounds" | "outbounds" | "observatory"
        )
    }) {
        return Err(Failure::Output);
    }
    // Xray requires an observatory when fallbackTag is present. Round-robin
    // without source probes has no health-based fallback. Do not introduce a
    // probe URL or direct traffic to a member after a failed lookup.
    root.remove("observatory");
    if let Some(groups) = root.get_mut("routing").and_then(|r| r.get_mut("balancers")) {
        for group in groups.as_array_mut().ok_or(Failure::Output)? {
            if group.pointer("/strategy/type").and_then(Value::as_str) != Some("roundRobin") {
                return Err(Failure::Output);
            }
            group
                .as_object_mut()
                .ok_or(Failure::Output)?
                .remove("fallbackTag");
        }
    }
    let Some([inbound]) = root
        .get_mut("inbounds")
        .and_then(Value::as_array_mut)
        .map(Vec::as_mut_slice)
    else {
        return Err(Failure::Host);
    };
    // A sniffed host must not override the address the client asked to route.
    inbound
        .as_object_mut()
        .ok_or(Failure::Host)?
        .remove("sniffing");
    if *inbound
        != json!({"tag":"mixed-in", "listen":"127.0.0.1", "protocol":"mixed", "port": mixed, "settings":{"udp":true}})
    {
        return Err(Failure::Host);
    }
    let outbounds = root
        .get_mut("outbounds")
        .and_then(Value::as_array_mut)
        .ok_or(Failure::Output)?;
    // Xray falls back to the first outbound. Keep it closed even when the
    // source never uses REJECT and the converter omits that handler.
    let deny = outbounds
        .iter()
        .position(|node| node.get("tag").and_then(Value::as_str) == Some("REJECT"))
        .map_or_else(|| reject_outbound(version), |i| outbounds.remove(i));
    outbounds.insert(0, deny);
    if let Some(path) = socket {
        let address = path
            .to_str()
            .filter(|s| s.starts_with('/') && s.len() < 104 && !s.chars().any(char::is_control))
            .ok_or(Failure::Host)?;
        root.insert("api".into(),json!({"tag":"api","listen":address,"services":["StatsService","RoutingService","HandlerService"]}));
        root.insert("stats".into(), json!({}));
    }
    Ok(())
}

/// No raw config or converter diagnostic is included in the error.
pub fn prepare(
    text: &str,
    build: &BuildFeatures,
    mixed: u16,
    socket: Option<&Path>,
    choices: &BTreeMap<usize, usize>,
) -> Result<Audited, Failure> {
    if build.identity.kind != KernelKind::Xray
        || renderer_supports(build.identity.kind, &build.identity.version)
            != Compatibility::Supported
    {
        return Err(Failure::Build);
    }
    if mixed == 0
        || (socket.is_some()
            && BalancerAccess::for_platform(build.identity.platform)
                == BalancerAccess::NoPrivateTransport)
    {
        return Err(Failure::Host);
    }
    let (mut config, doc) = decode(text, mixed)?;
    let paths = StaticPaths::capture(&config, &doc, choices).ok_or(Failure::Source)?;
    drop(doc);
    let mut menu = Menu::source(&config)?;
    let projection = Projection::project(&mut config, choices).map_err(Failure::Policy)?;
    let mut options = ConvertOptions::default();
    options.add_defaults = false;
    let version = &build.identity.version.version;
    options.xray_version = format!("{}.{}.{}", version.major, version.minor, version.patch)
        .parse()
        .map_err(|_error| Failure::Build)?;
    let target = submorph::target_by_id(KernelKind::Xray.id()).ok_or(Failure::Build)?;
    let converted = submorph::convert_config(
        &config,
        submorph::Diagnostics::default(),
        target.as_ref(),
        &options,
    );
    if !converted.diagnostics.items.is_empty() {
        return Err(Failure::Loss);
    }
    let mut output: Value =
        serde_json::from_str(&converted.output).map_err(|_error| Failure::Output)?;
    localize(&mut output, mixed, socket, options.xray_version)?;
    let mut controls = projection
        .bind(&output, options.xray_version)
        .map_err(Failure::Policy)?;
    if socket.is_none() {
        controls.clear();
    }
    menu.bind(&projection, &controls)?;
    let ranges = projection
        .verify_rules(&config.rules, &output)
        .map_err(Failure::Policy)?;
    let outbounds: BTreeMap<_, _> = output
        .get("outbounds")
        .and_then(Value::as_array)
        .ok_or(Failure::Output)?
        .iter()
        .filter_map(|item| Some((item.get("tag")?.as_str()?, item)))
        .collect();
    for (i, node) in config.proxies.iter().enumerate() {
        let actual = outbounds
            .get(Target::Node(i).tag().as_str())
            .ok_or(Failure::Node(i))?;
        if !endpoint(node, actual) {
            return Err(Failure::Node(i));
        }
    }
    let bytes = serde_json::to_vec(&output).map_err(|_error| Failure::Output)?;
    Ok(Audited {
        private_control: socket.is_some(),
        source_revision: Sha256::digest(text.as_bytes()).into(),
        build: build.clone(),
        bytes,
        controls,
        menu,
        paths: paths.into(),
        projection,
        ranges,
        mixed,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{BuildIdentity, KernelVersion, Platform};

    const SOURCE: &str = r"
proxies:
  - {name: a, type: socks5, server: 192.0.2.1, port: 1080}
  - {name: aa, type: socks5, server: 192.0.2.2, port: 1081}
  - {name: leaf, type: socks5, server: 192.0.2.3, port: 1082, dialer-proxy: Pick}
proxy-groups:
  - {name: Pick, type: select, proxies: [a, aa]}
  - {name: Pair, type: load-balance, strategy: round-robin, proxies: [Pick, leaf]}
  - {name: Combined, type: load-balance, strategy: round-robin, proxies: [Pair, a]}
rules:
  - DOMAIN,static.invalid,Pick
  - DOMAIN,deny.invalid,REJECT
  - MATCH,Combined
";
    fn build() -> Result<BuildFeatures, Failure> {
        let version = KernelVersion::parse_token("26.12.22").map_err(|_error| Failure::Build)?;
        let identity = BuildIdentity::new(
            KernelKind::Xray,
            version,
            Platform::Linux,
            "a".repeat(64),
            "b".repeat(64),
        )
        .ok_or(Failure::Build)?;
        Ok(BuildFeatures {
            identity,
            advertised: None,
        })
    }

    #[test]
    fn reject_and_unmatched_fallback_follow_the_checked_build() -> Result<(), Failure> {
        let mut build = build()?;
        let legacy = json!({"tag":"REJECT","protocol":"blackhole"});
        let firewall = json!({
            "tag":"REJECT", "protocol":"freedom",
            "settings":{"firewall":[{"action":"block","delay":0,"logLevel":"none"}]}
        });
        for (token, expected) in [
            ("26.12.21", &legacy),
            ("v26.12.22", &firewall),
            ("26.12.23+local", &firewall),
        ] {
            build.identity.version =
                KernelVersion::parse_token(token).map_err(|_e| Failure::Build)?;
            for source in ["rules: ['MATCH,REJECT']", "rules: ['MATCH,DIRECT']"] {
                let rendered = prepare(source, &build, 7891, None, &BTreeMap::new())?;
                let doc: Value =
                    serde_json::from_slice(rendered.bytes()).map_err(|_e| Failure::Output)?;
                assert_eq!(doc.pointer("/outbounds/0"), Some(expected));
            }
        }
        build.identity.version =
            KernelVersion::parse_token("27.1.1").map_err(|_e| Failure::Build)?;
        assert_eq!(
            prepare(SOURCE, &build, 7891, None, &BTreeMap::new()).err(),
            Some(Failure::Build)
        );
        Ok(())
    }

    #[test]
    fn reject_cannot_be_replaced_with_direct_or_conditional_freedom() -> Result<(), Failure> {
        let rendered = prepare(SOURCE, &build()?, 7891, None, &BTreeMap::new())?;
        let mut doc: Value =
            serde_json::from_slice(rendered.bytes()).map_err(|_e| Failure::Output)?;
        let projection = rendered.projection();
        assert!(projection.bind(&doc, XrayVersion::V26_11_9).is_err());
        for settings in [
            json!({}),
            json!({"firewall":[{"action":"allow","delay":0,"logLevel":"none"}]}),
            json!({"firewall":[{"action":"block","delay":0,"logLevel":"none","port":80}]}),
        ] {
            *doc.pointer_mut("/outbounds/0/settings")
                .ok_or(Failure::Output)? = settings;
            assert!(projection.bind(&doc, XrayVersion::V26_12_22).is_err());
        }
        Ok(())
    }

    #[test]
    fn refresh_remaps_static_paths_and_rechecks_dialers() -> Result<(), Failure> {
        let source = "mixed-port: 7891
mode: rule
proxies:
  - {name: a, type: socks5, server: 192.0.2.1, port: 1080}
  - {name: aa, type: socks5, server: 192.0.2.2, port: 1081, dialer-proxy: via}
  - {name: via, type: socks5, server: 192.0.2.3, port: 1082}
proxy-groups:
  - {name: Pick, type: select, proxies: [a, aa]}
rules: ['MATCH,Pick']";
        let build = build()?;
        let prior = prepare(source, &build, 7891, None, &BTreeMap::from([(0, 1)]))?.static_paths();
        let changed = source
            .replace("[a, aa]", "[aa, a]")
            .replace(
                "  - {name: Pick",
                "  - {name: Other, type: select, proxies: [a]}\n  - {name: Pick",
            )
            .replace("'MATCH,Pick'", "'DOMAIN,deny.invalid,REJECT','MATCH,Pick'");
        let refresh = |text: &str| {
            let (input, mixed, pins) = prior.refresh_input(text, None).ok_or(Failure::Source)?;
            let next = prepare(&input, &build, mixed, None, &pins)?;
            Ok::<_, Failure>((prior.retained_by(&next.static_paths()), next))
        };
        let (retained, next) = refresh(&changed)?;
        assert!(retained);
        assert_eq!(next.choices(), BTreeMap::from([(0, 0), (1, 0)]));
        assert_eq!(next.projection().rules, [Target::Reject, Target::Node(1)]);
        for port in ["1081", "1082"] {
            assert!(!refresh(&changed.replace(port, "1099"))?.0);
        }
        assert!(refresh(&source.replace("1080", "1099"))?.0);
        assert!(prior
            .refresh_input(&source.replace("aa", "bb"), None)
            .is_none());
        assert!(prior
            .refresh_input(&source.replace("Pick", "Other"), None)
            .is_none());
        Ok(())
    }

    #[test]
    fn static_choice_is_rerendered_and_only_real_balancers_can_be_written() -> Result<(), Failure> {
        let socket = Path::new("/private/runtime/api");
        let build = build()?;
        for choice in [0, 1] {
            let rendered = prepare(
                SOURCE,
                &build,
                7891,
                Some(socket),
                &BTreeMap::from([(0, choice)]),
            )?;
            assert_eq!(
                rendered.controls().keys().copied().collect::<Vec<_>>(),
                [1, 2]
            );
            assert_eq!(rendered.choices(), BTreeMap::from([(0, choice)]));
            assert_eq!(
                rendered.source_revision(),
                <[u8; 32]>::from(Sha256::digest(SOURCE.as_bytes()))
            );
            let caps = rendered.static_caps();
            assert_eq!(caps.control, crate::ControlDialect::LocalRpc);
            assert_eq!(caps.reload, crate::ReloadKind::Restart);
            assert_eq!(caps.group_kinds, [crate::GroupKind::LoadBalance]);
            assert!(!caps.runtime_mode_switch && !caps.runtime_tun_toggle && !caps.dns_query_api);
            assert_eq!(rendered.source_ranges(), [(0, 0), (1, 1), (2, 2)]);
            assert_eq!(
                rendered.projection().rules,
                [Target::Node(choice), Target::Reject, Target::Balancer(2)]
            );
            assert_eq!(rendered.projection().detours, [None, None, Some(choice)]);
            let doc: Value =
                serde_json::from_slice(rendered.bytes()).map_err(|_error| Failure::Output)?;
            assert_eq!(doc.pointer("/outbounds/0/tag"), Some(&json!("REJECT")));
            assert_eq!(doc.pointer("/log/loglevel"), Some(&json!("none")));
            assert_eq!(doc.pointer("/api/listen"), Some(&json!(socket)));
            for path in [
                "/observatory",
                "/dns",
                "/inbounds/0/sniffing",
                "/routing/balancers/0/fallbackTag",
            ] {
                assert!(doc.pointer(path).is_none());
            }
        }
        let restricted = prepare(SOURCE, &build, 7891, None, &BTreeMap::new())?;
        assert!(restricted.controls().is_empty());
        let mut windows = build;
        windows.identity.platform = Platform::Windows;
        assert_eq!(
            prepare(SOURCE, &windows, 7891, Some(socket), &BTreeMap::new()).err(),
            Some(Failure::Host)
        );
        let restricted = prepare(SOURCE, &windows, 7891, None, &BTreeMap::new())?;
        let doc: Value =
            serde_json::from_slice(restricted.bytes()).map_err(|_error| Failure::Output)?;
        assert!(doc.get("api").is_none() && restricted.controls().is_empty());
        assert_eq!(
            restricted.static_caps().control,
            crate::ControlDialect::None
        );
        Ok(())
    }

    #[test]
    fn menu_uses_source_order_for_static_and_expanded_order_for_balancers() -> Result<(), Failure> {
        let source = SOURCE.replace("192.0.2.1", "192.0.2.11");
        let choices = BTreeMap::from([(0, 1)]);
        for socket in [None, Some(Path::new("/private/runtime/api"))] {
            let rendered = prepare(&source, &build()?, 7891, socket, &choices)?;
            assert!(rendered.menu().allows_static(0, 1));
            assert!(!rendered.menu().allows_static(0, 2));
            assert!(!rendered.menu().allows_static(1, 0));
            let data = serde_json::to_value(rendered.menu()).map_err(|_error| Failure::Output)?;
            let mut rows =
                vec![json!({"slot":0,"name":5,"members":[2,3],"kind":"static","selected":1})];
            if socket.is_some() {
                rows.push(json!({"slot":1,"name":6,"members":[3,4],"kind":"balancer"}));
                rows.push(json!({"slot":2,"name":7,"members":[3,4,2],"kind":"balancer"}));
            }
            assert_eq!(
                data,
                json!({"names":["DIRECT","REJECT","a","aa","leaf","Pick","Pair","Combined"],"groups":rows})
            );
        }
        Ok(())
    }

    #[test]
    fn host_and_policy_loss_block_before_launch() -> Result<(), Failure> {
        let build = build()?;
        for text in [
            format!("{SOURCE}allow-lan: true"),
            format!("{SOURCE}dns: {{enable: true}}"),
            SOURCE.replace("192.0.2.1,", "example.invalid,"),
            SOURCE.replace("round-robin", "consistent-hashing"),
            SOURCE.replace("[a, aa]", "[a, missing]"),
            SOURCE.replace(
                "port: 1081",
                "port: 1081, tls: true, skip-cert-verify: true",
            ),
            SOURCE.replace("MATCH,Combined", "NETWORK,tcp,Combined"),
        ] {
            assert!(prepare(&text, &build, 7891, None, &BTreeMap::new()).is_err());
        }
        let direct = prepare(
            "rules: ['MATCH,DIRECT']",
            &build,
            7891,
            None,
            &BTreeMap::new(),
        )?;
        assert_eq!(direct.projection().rules, [Target::Direct]);
        Ok(())
    }
}
