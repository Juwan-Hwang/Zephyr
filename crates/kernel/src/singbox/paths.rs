//! Compare the actual outbound graph with the canonical snapshot. Only indices
//! and reason codes may leave the backend, never endpoint or selection names.
use super::{rules::BoundRules, slots::validate_edges};
use crate::ImpactCode;
use serde_json::Value as Json;
use serde_yaml::Value as Yaml;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Location {
    Outbound(usize),
    Endpoint(usize),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathIssue {
    Graph,
    Selector(usize),
    Global(ImpactCode),
    Proxy(usize, ImpactCode),
    Group(usize, ImpactCode),
    Selection(usize, ImpactCode),
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum SelectionOrigin {
    Manual,
    Remembered,
    Automatic,
}

// Names are profile data. Never expose the pair in diagnostic output.
pub struct Selection<'a> {
    pub group: &'a str,
    pub member: &'a str,
    pub origin: SelectionOrigin,
}

impl Selection<'_> {
    #[must_use]
    pub const fn requires_restore(&self) -> bool {
        matches!(
            self.origin,
            SelectionOrigin::Manual | SelectionOrigin::Remembered
        )
    }
}

/// An additional reference to a selector member, before deduplication.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RepeatedMember {
    pub group: usize,
    pub expanded: usize,
    pub retained: usize,
}

/// Indices in each vector refer to the corresponding source sequence. Missing
/// nodes still need to be checked against routes, DNS and listener policies.
pub struct Paths {
    pub proxies: Vec<Option<Location>>,
    /// Private transport outbounds by original proxy index. These are never
    /// independent destinations or selectable group members.
    pub transports: BTreeMap<usize, Location>,
    pub providers: BTreeMap<usize, super::ProviderNode>,
    pub groups: Vec<Location>,
    pub repeated: Vec<RepeatedMember>,
    pub unused_providers: Vec<usize>,
    /// Indices into the supplied selections. Read back these exact choices
    /// before accepting the new run. Automatic observations are never writes.
    pub restore: Vec<usize>,
}

type Index<'a> = BTreeMap<&'a str, (Location, &'a Json)>;

fn index(output: &Json) -> Result<Index<'_>, PathIssue> {
    super::slots::validate_selectors(output).map_err(PathIssue::Selector)?;
    validate_edges(output).map_err(|_issue| PathIssue::Graph)?;
    let mut result = BTreeMap::new();
    for section in ["outbounds", "endpoints"] {
        let Some(list) = output.get(section) else {
            continue;
        };
        for (i, node) in list.as_array().ok_or(PathIssue::Graph)?.iter().enumerate() {
            let tag = node
                .get("tag")
                .and_then(Json::as_str)
                .ok_or(PathIssue::Graph)?;
            let location = if section == "endpoints" {
                Location::Endpoint(i)
            } else {
                Location::Outbound(i)
            };
            result.insert(tag, (location, node));
        }
    }
    let (_, direct) = result.get("DIRECT").ok_or(PathIssue::Graph)?;
    if direct.get("type").and_then(Json::as_str) != Some("direct") || direct.get("detour").is_some()
    {
        return Err(PathIssue::Graph);
    }
    Ok(result)
}

fn list<'a>(source: &'a Yaml, key: &str) -> Result<&'a [Yaml], PathIssue> {
    match source.get(key) {
        Some(value) => value
            .as_sequence()
            .map(Vec::as_slice)
            .ok_or(PathIssue::Graph),
        None => Ok(&[]),
    }
}

// Check both parts of a Shadowsocks + ShadowTLS connection before looking
// for the remote endpoint and any original dialer on the transport.
fn shadow_tls<'a>(
    node: &Yaml,
    name: &str,
    outer: &Json,
    targets: &Index<'a>,
) -> Option<(Location, &'a Json)> {
    let tag = format!("{name}/shadowtls");
    let &(location, inner) = targets.get(tag.as_str())?;
    let opts = node.get("plugin-opts")?.as_mapping()?;
    let version = opts.get("version").map_or(Some(2), Yaml::as_u64)?;
    let fingerprint = node
        .get("client-fingerprint")
        .map_or(Some("chrome"), Yaml::as_str)?;
    let password = opts.get("password");
    if !matches!(location, Location::Outbound(_))
        || outer.get("type")? != "shadowsocks"
        || outer.get("detour")?.as_str()? != tag
        || outer.get("server").is_some()
        || outer.get("server_port").is_some()
        || outer.get("method")? != node.get("cipher")?.as_str()?
        || outer.get("password")? != node.get("password")?.as_str()?
        || inner.get("type")? != "shadowtls"
        || inner.get("version")?.as_u64()? != version
        || password.is_some_and(|v| !v.is_string())
        || inner.get("password").and_then(Json::as_str) != password.and_then(Yaml::as_str)
        || inner.get("tls")?
            != &serde_json::json!({
                "enabled": true, "server_name": opts.get("host")?.as_str()?,
                "utls": { "enabled": true, "fingerprint": fingerprint }
            })
        || ["interface-name", "routing-mark", "ip-version"]
            .iter()
            .any(|key| node.get(*key).is_some())
    {
        return None;
    }
    Some((location, inner))
}

// submorph removes the built-in DIRECT dialer and reports FieldDropped.
// Only a literal-IP server with no routing overrides can use an unqualified
// dial in its place. The original diagnostic stays in the preview.
fn equivalent_direct(source: &Yaml, node: &Yaml, actual: &Json, targets: &Index<'_>) -> bool {
    targets.get("DIRECT").map(|(_, v)| *v)
        == Some(&serde_json::json!({"type":"direct","tag":"DIRECT"}))
        && node
            .get("server")
            .and_then(Yaml::as_str)
            .is_some_and(|server| server.parse::<std::net::IpAddr>().is_ok())
        && actual.get("server").and_then(Json::as_str) == node.get("server").and_then(Yaml::as_str)
        && actual.get("detour").is_none()
        && [
            "interface-name",
            "routing-mark",
            "ip-version",
            "bind-interface",
            "mptcp",
            "tfo",
        ]
        .iter()
        .all(|key| source.get(*key).is_none() && node.get(*key).is_none())
        && ["tun", "hosts", "dns", "tcp-concurrent"]
            .iter()
            .all(|key| source.get(*key).is_none())
        && [
            "bind_interface",
            "routing_mark",
            "domain_resolver",
            "inet4_bind_address",
            "inet6_bind_address",
            "network_strategy",
        ]
        .iter()
        .all(|key| actual.get(*key).is_none())
}

// Source protocols whose default differs from the target. Keep the target
// type with the name so no patch can turn another protocol into this one.
pub(super) const OPT_IN_DATAGRAMS: &[(&str, &str)] = &[
    ("socks5", "socks"),
    ("ss", "shadowsocks"),
    ("shadowsocks", "shadowsocks"),
    ("vmess", "vmess"),
    ("vless", "vless"),
    ("trojan", "trojan"),
];

fn opt_in_datagrams(kind: &str) -> Option<&'static str> {
    OPT_IN_DATAGRAMS
        .iter()
        .find_map(|&(source, target)| kind.eq_ignore_ascii_case(source).then_some(target))
}

// Apply the source UDP default after variant replay. A target patch can
// cause the converter to reparse the node and discard temporary IR defaults.
// An explicit or malformed value is checked independently in proxy().
pub(super) fn bind_datagram_network(source: &Yaml, output: &mut Json) {
    let mut tcp = BTreeMap::new();
    for node in source
        .get("proxies")
        .and_then(Yaml::as_sequence)
        .into_iter()
        .flatten()
    {
        let Some(form) = crate::canonical::target_form(node, crate::KernelKind::SingBox.id())
        else {
            continue;
        };
        if form.get("udp").is_none_or(|v| v.as_bool() == Some(false)) {
            if let (Some(name), Some(protocol)) = (
                node.get("name").and_then(Yaml::as_str),
                form.get("type")
                    .and_then(Yaml::as_str)
                    .and_then(opt_in_datagrams),
            ) {
                tcp.insert(name, protocol);
            }
        }
    }
    for item in output
        .get_mut("outbounds")
        .and_then(Json::as_array_mut)
        .into_iter()
        .flatten()
    {
        if item
            .get("tag")
            .and_then(Json::as_str)
            .and_then(|tag| tcp.get(tag))
            .is_some_and(|kind| item.get("type").and_then(Json::as_str) == Some(*kind))
        {
            if let Some(fields) = item.as_object_mut() {
                fields.entry("network").or_insert_with(|| Json::from("tcp"));
            }
        }
    }
}

// Check the replayed variant independently of submorph. A missing target
// value means zero. Reject malformed values and competing source aliases.
fn vmess_alter_id(node: &Yaml, actual: &Json) -> bool {
    let mut source = None;
    for (key, value) in node.as_mapping().into_iter().flatten() {
        let Some(name) = key.as_str() else {
            return false;
        };
        if name.eq_ignore_ascii_case("alterId") || name.eq_ignore_ascii_case("alter-id") {
            if source.is_some() {
                return false;
            }
            let Some(n) = value.as_u64().or_else(|| value.as_str()?.parse().ok()) else {
                return false;
            };
            source = Some(n);
        }
    }
    let expected = source.unwrap_or(0);
    u16::try_from(expected).is_ok()
        && actual.get("alter_id").map_or(Some(0), Json::as_u64) == Some(expected)
}

fn proxy(
    source: &Yaml,
    node: &Yaml,
    i: usize,
    targets: &Index<'_>,
    transports: &mut BTreeMap<usize, Location>,
) -> Result<Option<Location>, PathIssue> {
    let name = node
        .get("name")
        .and_then(Yaml::as_str)
        .ok_or(PathIssue::Graph)?;
    let Some(&(location, actual)) = targets.get(name) else {
        return Ok(None);
    };
    let kind = node
        .get("type")
        .and_then(Yaml::as_str)
        .ok_or(PathIssue::Graph)?;
    let real = actual
        .get("type")
        .and_then(Json::as_str)
        .ok_or(PathIssue::Graph)?;
    if real == "direct" && kind != "direct" {
        return Err(PathIssue::Proxy(i, ImpactCode::ImplicitDirect));
    }
    if matches!(real, "selector" | "urltest") {
        return Err(PathIssue::Proxy(i, ImpactCode::PathUnknown));
    }
    if kind.eq_ignore_ascii_case("http") && real != "http" {
        return Err(PathIssue::Proxy(i, ImpactCode::ProtectionLost));
    }
    if kind.eq_ignore_ascii_case("vmess") && !vmess_alter_id(node, actual) {
        return Err(PathIssue::Proxy(i, ImpactCode::ProtectionLost));
    }
    if let Some(protocol) = opt_in_datagrams(kind) {
        let udp = node.get("udp").map_or(Some(false), Yaml::as_bool);
        let network_matches = match udp {
            Some(true) => actual.get("network").is_none(),
            Some(false) => actual.get("network").and_then(Json::as_str) == Some("tcp"),
            None => false,
        };
        if real != protocol
            || (real == "socks" && actual.get("version").and_then(Json::as_str) != Some("5"))
            || !network_matches
        {
            return Err(PathIssue::Proxy(i, ImpactCode::ProtectionLost));
        }
    }
    let remote = if matches!(kind, "ss" | "shadowsocks")
        && node.get("plugin").and_then(Yaml::as_str) == Some("shadow-tls")
    {
        let (transport, inner) = shadow_tls(node, name, actual, targets)
            .filter(|_| matches!(location, Location::Outbound(_)))
            .ok_or(PathIssue::Proxy(i, ImpactCode::ProtectionLost))?;
        transports.insert(i, transport);
        inner
    } else {
        actual
    };
    let native = kind == crate::canonical::NATIVE_TYPE;
    let expected = if native {
        node.get("outbound").and_then(|o| o.get("detour"))
    } else {
        node.get("dialer-proxy")
    };
    let detour = expected
        .map(|v| v.as_str().ok_or(PathIssue::Graph))
        .transpose()?
        .filter(|s| !s.is_empty());
    let omitted_direct =
        !native && detour == Some("DIRECT") && equivalent_direct(source, node, actual, targets);
    if !omitted_direct && detour != remote.get("detour").and_then(Json::as_str) {
        return Err(PathIssue::Proxy(i, ImpactCode::DialerLost));
    }
    if !native {
        if let Some(server) = node.get("server") {
            let destination = if real == "wireguard" {
                actual.pointer("/peers/0/address")
            } else {
                remote.get("server")
            };
            if server.as_str().is_none() || server.as_str() != destination.and_then(Json::as_str) {
                return Err(PathIssue::Proxy(i, ImpactCode::PathUnknown));
            }
        }
        if let Some(port) = node.get("port") {
            let destination = if real == "wireguard" {
                actual.pointer("/peers/0/port")
            } else {
                remote.get("server_port")
            };
            let number = port.as_u64().or_else(|| port.as_str()?.parse::<u64>().ok());
            if number.is_none() || number != destination.and_then(Json::as_u64) {
                return Err(PathIssue::Proxy(i, ImpactCode::PathUnknown));
            }
        }
    }
    Ok(Some(location))
}

// The pinned kernel accepts a longer period in check, but refuses to
// start when the default thirty-minute idle timeout is shorter than it.
// Preserve the period. Only extend the timeout where strictly necessary.
fn idle_timeout(seconds: u64) -> Option<String> {
    (seconds > 1800).then(|| format!("{seconds}s"))
}

pub(super) fn bind_test_intervals(output: &mut Json) {
    for item in output
        .get_mut("outbounds")
        .and_then(Json::as_array_mut)
        .into_iter()
        .flatten()
    {
        if item.get("type").and_then(Json::as_str) != Some("urltest") {
            continue;
        }
        let interval = item
            .get("interval")
            .and_then(Json::as_str)
            .and_then(|value| value.strip_suffix('s')?.parse().ok());
        if let Some(timeout) = interval.and_then(idle_timeout) {
            if let Some(fields) = item.as_object_mut() {
                fields
                    .entry("idle_timeout")
                    .or_insert(Json::String(timeout));
            }
        }
    }
}

fn interval_matches(node: &Yaml, actual: &Json) -> bool {
    let Some(raw) = node.get("interval") else {
        return actual.get("interval").is_none() && actual.get("idle_timeout").is_none();
    };
    let Some(seconds) = raw.as_u64().filter(|v| *v > 0 && u32::try_from(*v).is_ok()) else {
        return false;
    };
    actual.get("interval") == Some(&Json::String(format!("{seconds}s")))
        && actual.get("idle_timeout") == idle_timeout(seconds).map(Json::String).as_ref()
}

fn group(source: &Yaml, node: &Yaml, i: usize, targets: &Index<'_>) -> Result<Location, PathIssue> {
    let issue = |code| PathIssue::Group(i, code);
    let name = node
        .get("name")
        .and_then(Yaml::as_str)
        .ok_or(PathIssue::Graph)?;
    let &(location, actual) = targets
        .get(name)
        .ok_or_else(|| issue(ImpactCode::GroupLosesExit))?;
    let kind = match node.get("type").and_then(Yaml::as_str) {
        Some("select") => "selector",
        Some("url-test" | "fallback" | "load-balance" | "smart") => "urltest",
        _ => return Err(issue(ImpactCode::PathUnknown)),
    };
    if actual.get("type").and_then(Json::as_str) != Some(kind)
        || (kind == "urltest" && !interval_matches(node, actual))
        || [
            "use",
            "filter",
            "exclude-filter",
            "exclude-type",
            "include-all-providers",
            "dialer-proxy",
        ]
        .iter()
        .any(|key| node.get(*key).is_some_and(|v| v.as_bool() != Some(false)))
    {
        return Err(issue(ImpactCode::PathUnknown));
    }
    let flag = |key: &str| {
        node.get(key).map_or(Ok(false), |v| {
            v.as_bool().ok_or_else(|| issue(ImpactCode::PathUnknown))
        })
    };
    let all = flag("include-all")?;
    let proxies = flag("include-all-proxies")?;
    if all
        && source
            .get("proxy-providers")
            .is_some_and(|v| !v.as_mapping().is_some_and(serde_yaml::Mapping::is_empty))
    {
        return Err(issue(ImpactCode::PathUnknown));
    }
    let mut expected = list(node, "proxies")?
        .iter()
        .map(|v| v.as_str().ok_or(PathIssue::Graph))
        .collect::<Result<Vec<_>, _>>()?;
    if all || proxies {
        let mut seen: BTreeSet<_> = expected.iter().copied().collect();
        for entry in list(source, "proxies")? {
            let tag = entry
                .get("name")
                .and_then(Yaml::as_str)
                .ok_or(PathIssue::Graph)?;
            if seen.insert(tag) {
                expected.push(tag);
            }
        }
    }
    let members = actual
        .get("outbounds")
        .and_then(Json::as_array)
        .ok_or_else(|| issue(ImpactCode::GroupLosesExit))?;
    if expected.is_empty() || members.is_empty() {
        return Err(issue(ImpactCode::GroupLosesExit));
    }
    if !expected
        .iter()
        .copied()
        .map(Some)
        .eq(members.iter().map(Json::as_str))
    {
        let reason = if members.first().and_then(Json::as_str) == Some("DIRECT")
            && expected.first().copied() != Some("DIRECT")
        {
            ImpactCode::ImplicitDirect
        } else if expected
            .iter()
            .any(|entry| matches!(*entry, "REJECT" | "REJECT-DROP"))
        {
            ImpactCode::RejectionWeakened
        } else {
            ImpactCode::GroupLosesExit
        };
        return Err(issue(reason));
    }
    let first = expected.first().copied();
    let selected = node.get("default-selected").map_or(first, Yaml::as_str);
    let effective = actual.get("default").map_or(first, Json::as_str);
    if effective != selected || node.get("default").is_some_and(|v| v.as_str() != selected) {
        return Err(issue(ImpactCode::SelectionLost));
    }
    Ok(location)
}

// A latency race can choose a reachable direct path while the preferred
// proxy is still healthy. Follow only membership edges: a proxy's dialer
// governs its connection to the proxy server, not the final destination.
fn check_automatic_groups(source: &Yaml, targets: &Index<'_>) -> Result<(), PathIssue> {
    let mut pending = Vec::new();
    for (i, group) in list(source, "proxy-groups")?.iter().enumerate() {
        if matches!(
            group.get("type").and_then(Yaml::as_str),
            Some("fallback" | "load-balance" | "smart")
        ) {
            let name = group
                .get("name")
                .and_then(Yaml::as_str)
                .ok_or(PathIssue::Graph)?;
            pending.push((i, name, false));
        }
    }
    // validate_edges proved this is a DAG. Memoize homogeneous subtrees
    // so overlapping groups do not repeatedly walk the same members.
    let mut direct = BTreeMap::new();
    while let Some((origin, name, leaving)) = pending.pop() {
        if direct.contains_key(name) {
            continue;
        }
        let (_, node) = targets.get(name).ok_or(PathIssue::Graph)?;
        let is_direct = match node.get("type").and_then(Json::as_str) {
            Some("direct") if name == "DIRECT" => true,
            Some("direct") | None => return Err(PathIssue::Group(origin, ImpactCode::PathUnknown)),
            Some("selector" | "urltest") => {
                let members = node
                    .get("outbounds")
                    .and_then(Json::as_array)
                    .ok_or(PathIssue::Graph)?;
                if !leaving {
                    pending.push((origin, name, true));
                    for member in members {
                        pending.push((origin, member.as_str().ok_or(PathIssue::Graph)?, false));
                    }
                    continue;
                }
                let mut exits = members.iter().map(|m| {
                    m.as_str()
                        .and_then(|tag| direct.get(tag))
                        .copied()
                        .ok_or(PathIssue::Graph)
                });
                let first = exits.next().ok_or(PathIssue::Graph)??;
                for exit in exits {
                    if exit? != first {
                        return Err(PathIssue::Group(origin, ImpactCode::ImplicitDirect));
                    }
                }
                first
            }
            Some(_) => false,
        };
        direct.insert(name, is_direct);
    }
    Ok(())
}

// The controller inserts GLOBAL when the source has no explicit group of
// that name. Its ordered choices and default are also effective policy.
fn global(
    source: &Yaml,
    targets: &Index<'_>,
    speed: bool,
    transports: usize,
    own: usize,
) -> Result<(), PathIssue> {
    let mut names = vec!["DIRECT", "REJECT"];
    let mut provided = 0;
    for (index, entry) in list(source, "proxies")?.iter().enumerate() {
        let tag = entry
            .get("name")
            .and_then(Yaml::as_str)
            .ok_or(PathIssue::Graph)?;
        if targets.contains_key(tag) {
            if index < own {
                names.push(tag);
            } else {
                provided += 1;
            }
        }
    }
    let mut explicit = false;
    for entry in list(source, "proxy-groups")? {
        let tag = entry
            .get("name")
            .and_then(Yaml::as_str)
            .ok_or(PathIssue::Graph)?;
        explicit |= tag == "GLOBAL";
        names.push(tag);
    }
    // An explicit source group already accounts for GLOBAL. Only the
    // implicit version introduces both GLOBAL and the block outbound.
    let expected = if explicit {
        names.len() - usize::from(!speed)
    } else {
        names.len() + 1
    };
    if expected + transports + provided != targets.len() {
        return Err(PathIssue::Graph);
    }
    let (_, node) = targets
        .get("GLOBAL")
        .ok_or(PathIssue::Global(ImpactCode::GroupLosesExit))?;
    if (!explicit || speed)
        && targets.get("REJECT").map(|(_, v)| *v)
            != Some(&serde_json::json!({"type":"block","tag":"REJECT"}))
    {
        return Err(PathIssue::Global(ImpactCode::RejectionWeakened));
    }
    if explicit {
        return Ok(());
    }
    if node.get("type").and_then(Json::as_str) != Some("selector") {
        return Err(PathIssue::Global(ImpactCode::PathUnknown));
    }
    let members = node
        .get("outbounds")
        .and_then(Json::as_array)
        .ok_or(PathIssue::Graph)?;
    if !names
        .iter()
        .copied()
        .map(Some)
        .eq(members.iter().map(Json::as_str))
    {
        return Err(PathIssue::Global(ImpactCode::GroupLosesExit));
    }
    if node
        .get("default")
        .is_some_and(|v| v.as_str() != names.first().copied())
    {
        return Err(PathIssue::Global(ImpactCode::SelectionLost));
    }
    Ok(())
}

impl BoundRules {
    /// Check every remembered and currently selected pair, including GLOBAL.
    /// Route checks must still prove that every missing node is unreferenced.
    pub(super) fn audit_paths(&self, selections: &[Selection<'_>]) -> Result<Paths, PathIssue> {
        let source = &self.managed.0.source;
        let targets = index(&self.managed.0.output)?;
        let mut transports = BTreeMap::new();
        let public = self.managed.0.public_tags();
        let proxies = list(source, "proxies")?
            .iter()
            .enumerate()
            .map(|(i, node)| {
                let form = crate::canonical::target_form(node, crate::KernelKind::SingBox.id())
                    .ok_or(PathIssue::Proxy(i, ImpactCode::PathUnknown))?;
                if [
                    form.get("dialer-proxy"),
                    form.get("outbound").and_then(|out| out.get("detour")),
                ]
                .into_iter()
                .flatten()
                .filter_map(Yaml::as_str)
                .any(|target| !target.is_empty() && !public.contains(target))
                {
                    return Err(PathIssue::Proxy(i, ImpactCode::DialerLost));
                }
                proxy(source, &form, i, &targets, &mut transports)
            })
            .collect::<Result<_, _>>()?;
        let groups = list(source, "proxy-groups")?
            .iter()
            .enumerate()
            .map(|(i, node)| {
                if self.managed.2 != Some(i) {
                    if node.get("x-zephyr-owner").is_some() {
                        return Err(PathIssue::Group(i, ImpactCode::ProtectionLost));
                    }
                    return group(source, node, i, &targets);
                }
                let tag = node
                    .get("name")
                    .and_then(Yaml::as_str)
                    .ok_or(PathIssue::Graph)?;
                let &(location, actual) = targets.get(tag).ok_or(PathIssue::Graph)?;
                let issue = PathIssue::Group(i, ImpactCode::ProtectionLost);
                if actual != &super::speed::selector(&self.managed.0).map_err(|_error| issue)? {
                    return Err(issue);
                }
                Ok(location)
            })
            .collect::<Result<_, _>>()?;
        global(
            source,
            &targets,
            self.managed.2.is_some(),
            transports.len(),
            self.managed.0.expansion.own,
        )?;
        check_automatic_groups(source, &targets)?;
        let remember = super::post::remember(source).map_err(|_issue| PathIssue::Graph)?;
        let mut restore = Vec::new();
        let mut pending = BTreeSet::new();
        for (i, selection) in selections.iter().enumerate() {
            let lost = PathIssue::Selection(i, ImpactCode::SelectionLost);
            let (_, node) = targets.get(selection.group).ok_or(lost)?;
            let mut matches = node
                .get("outbounds")
                .and_then(Json::as_array)
                .ok_or(lost)?
                .iter()
                .filter(|v| v.as_str() == Some(selection.member));
            if matches.next().is_none() || matches.next().is_some() {
                return Err(lost);
            }
            if selection.requires_restore() {
                if (selection.origin == SelectionOrigin::Remembered && !remember)
                    || (self.managed.2.is_some() && selection.group == super::speed::GROUP)
                    || node.get("type").and_then(Json::as_str) != Some("selector")
                    || !pending.insert(selection.group)
                {
                    return Err(lost);
                }
                restore.push(i);
            }
        }
        Ok(Paths {
            proxies,
            transports,
            providers: self.managed.0.expansion.origins.clone(),
            repeated: self.managed.0.expansion.repeated.clone(),
            unused_providers: self.managed.0.expansion.unused.clone(),
            groups,
            restore,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::singbox::{
        post::Host,
        render::{tests::build, translate, Providers},
        NativeTrust,
    };
    use serde_json::json;

    const SOURCE: &str = "mixed-port: 17890\nexternal-controller: 127.0.0.1:19090\nsecret: abcdefghijklmnopqrstuvwxyz012345\nproxies:\n  - {name: A, type: socks5, server: a.invalid, port: 1234, udp: true, dialer-proxy: B}\n  - {name: B, type: socks5, server: b.invalid, port: 4321, udp: true}\nproxy-groups: [{type: select, name: G, proxies: [A, DIRECT]}]\nrules: ['MATCH,G']\n";

    fn rule_lines(source: &Yaml) -> Vec<&str> {
        source
            .get("rules")
            .and_then(Yaml::as_sequence)
            .into_iter()
            .flatten()
            .filter_map(Yaml::as_str)
            .collect()
    }

    fn bound(text: &str) -> Result<BoundRules, PathIssue> {
        with_providers(text, Providers::default())
    }

    fn with_providers(text: &str, providers: Providers) -> Result<BoundRules, PathIssue> {
        let mut build_info = build("1.14.10").map_err(|_error| PathIssue::Graph)?;
        build_info.advertised = Some(vec![
            crate::Feature::ClashApi,
            crate::Feature::Utls,
            crate::Feature::Quic,
        ]);
        translate(text, &build_info, providers, NativeTrust::Unconfirmed)
            .map_err(|_error| PathIssue::Graph)?
            .apply_host(&Host {
                profile_id: "a",
                controller_port: 19090,
                secret: "abcdefghijklmnopqrstuvwxyz012345",
            })
            .map_err(|_error| PathIssue::Graph)?
            .collect_rules([1; 32])
            .map_err(|_error| PathIssue::Graph)?
            .bind(BTreeMap::new())
            .map_err(|_error| PathIssue::Graph)
    }

    #[test]
    fn local_launch_checks_every_required_socket_by_transport() -> Result<(), PathIssue> {
        use crate::NativeTransport::{Tcp, Udp};
        use std::{collections::BTreeSet, net::SocketAddr};
        let local = |port| SocketAddr::from(([127, 0, 0, 1], port));
        let source = format!("{SOURCE}dns: {{enable: true, listen: '[::1]:1053', nameserver: ['127.0.0.1:15353']}}\n");
        let dns = SocketAddr::from((std::net::Ipv6Addr::LOCALHOST, 1053));
        let audit = bound(&source)?
            .finish(&[])
            .map_err(|_issue| PathIssue::Graph)?;
        assert_eq!(
            audit.loopback_bindings(),
            Some(BTreeSet::from([
                (local(17890), Tcp),
                (local(19090), Tcp),
                (dns, Tcp),
                (dns, Udp)
            ]))
        );
        let lan = format!("{SOURCE}allow-lan: true\n");
        assert!(bound(&lan)?
            .finish(&[])
            .map_err(|_issue| PathIssue::Graph)?
            .loopback_bindings()
            .is_none());
        Ok(())
    }

    #[test]
    fn private_tun_is_distinct_from_ordinary_launch_and_requires_full_capture(
    ) -> Result<(), PathIssue> {
        let source = SOURCE.replace("mixed-port: 17890", "tun: {enable: true, dns-hijack: ['any:53','tcp://any:53'], strict-route: true, device: utun9, stack: system}");
        let finish = |text: &str| bound(text)?.finish(&[]).map_err(|_issue| PathIssue::Graph);
        let config = finish(&source)?;
        assert!(config.loopback_bindings().is_none());
        let plan = config.private_tun().ok_or(PathIssue::Graph)?;
        assert_eq!(plan.controller.to_string(), "127.0.0.1:19090");
        assert_eq!(plan.interface.as_deref(), Some("utun9"));
        assert_eq!(plan.ipv4, ([172, 19, 0, 1].into(), 30));
        assert_eq!(
            plan.ipv6,
            ([0xfdfe, 0xdcba, 0x9876, 0, 0, 0, 0, 1].into(), 126)
        );
        assert!(plan.strict_route);
        let rotated = config
            .rotate_controller("1234567890abcdef1234567890abcdef")
            .map_err(|_issue| PathIssue::Graph)?;
        assert!(rotated.private_tun() == Some(plan));
        assert!(finish(SOURCE)?.private_tun().is_none());
        for text in [
            format!("{source}mixed-port: 17890\n"),
            source.replace("device: utun9", "auto-route: false"),
            source.replace("device: utun9", "route-exclude-address: ['192.0.2.0/24']"),
            source.replace("device: utun9", "route-address: ['10.0.0.0/8']"),
            source.replace("device: utun9", "inet4-address: ['172.19.0.1/30']"),
        ] {
            let rejected = finish(&text)?;
            assert!(rejected.private_tun().is_none());
            assert!(rejected.loopback_bindings().is_none());
        }
        Ok(())
    }

    #[test]
    fn desktop_probe_inputs_only_follow_audited_global_listeners() -> Result<(), PathIssue> {
        use crate::control::{Fact, Mode, ProxyEndpoint, RuntimeFacts};
        for (input, endpoint) in [
            ("mixed-port: 17890\nport: 8000\nsocks-port: 7891", Some(ProxyEndpoint::http(17890))),
            ("port: 8000\nsocks-port: 7891", Some(ProxyEndpoint::http(8000))),
            ("socks-port: 7891", Some(ProxyEndpoint::socks5h(7891))),
            ("mixed-port: 17890\nallow-lan: true", Some(ProxyEndpoint::http(17890))),
            ("mixed-port: 17890\nallow-lan: true\nbind-address: '::1'", None),
            ("mixed-port: 17890\nauthentication: ['private:password']", None),
            ("listeners: [{type: mixed, listen: '127.0.0.1', name: mixed-in, port: 7891, proxy: DIRECT}]", None),
        ] {
            let text = SOURCE.replace("mixed-port: 17890", input);
            let audited = bound(&text)?.finish(&[]).map_err(|_issue| PathIssue::Graph)?;
            let facts = RuntimeFacts {
                mode: Fact::Expected(Mode::Rule),
                endpoint: Fact::Expected(endpoint),
                tun_enabled: Fact::Expected(false),
            };
            assert_eq!(audited.expected_facts(), facts);
            assert_eq!(facts.endpoint.confirmed(), None);
            let rotated = audited.rotate_controller("1234567890abcdef1234567890abcdef").map_err(|_issue| PathIssue::Graph)?;
            assert_eq!(rotated.expected_facts(), facts);
        }
        Ok(())
    }

    #[test]
    fn final_bytes_require_all_audits_and_only_count_each_loss_once() -> Result<(), PathIssue> {
        let source = SOURCE.replace("proxy-groups:", "  - {name: secret-node, type: unsupported, server: hidden.invalid, port: 77}\nproxy-groups:");
        let accepted = bound(&source)?
            .finish(&recorded(
                SOURCE,
                &[selected("A", SelectionOrigin::Manual)],
            )?)
            .map_err(|_issue| PathIssue::Graph)?;
        assert_eq!(accepted.profile_id(), "a");
        assert_eq!(accepted.paths().restore, vec![0]);
        assert_eq!(accepted.listeners().len(), 1);
        assert_eq!(accepted.report().impacts.len(), 1);
        assert!(!format!("{:?}", accepted.report()).contains("secret-node"));
        let bytes = std::str::from_utf8(accepted.bytes()).map_err(|_error| PathIssue::Graph)?;
        assert!(!bytes.contains("hidden.invalid"));
        assert!(accepted.manifest().is_empty() && accepted.files().is_empty());
        for (path, bad) in [
            ("/outbounds/2/server", json!("elsewhere.invalid")),
            ("/route/final", json!("DIRECT")),
            ("/inbounds/0/listen", json!("0.0.0.0")),
            ("/dns/final", json!("unexpected")),
        ] {
            let mut candidate = bound(SOURCE)?;
            *candidate
                .managed
                .0
                .output
                .pointer_mut(path)
                .ok_or(PathIssue::Graph)? = bad;
            assert!(candidate.finish(&[]).is_err());
        }
        let mut external = bound(SOURCE)?;
        external
            .managed
            .0
            .output
            .pointer_mut("/outbounds/2")
            .and_then(Json::as_object_mut)
            .ok_or(PathIssue::Graph)?
            .insert("certificate_path".to_owned(), json!("other.pem"));
        assert_eq!(
            external.finish(&[]).err(),
            Some(crate::managed::AuditIssue::UnboundResource)
        );
        Ok(())
    }

    #[test]
    fn terminal_udp_must_be_decided_by_an_explicit_capable_route() -> Result<(), PathIssue> {
        let source = SOURCE
            .replace(", udp: true", "")
            .replace(", dialer-proxy: B", "");
        for (kind, group) in [
            ("socks5", "[A]"),
            ("socks5, udp: false", "[A]"),
            ("http", "[A]"),
            ("socks5", "[A, DIRECT]"),
        ] {
            let text = source
                .replace(
                    "type: socks5, server: a",
                    &format!("type: {kind}, server: a"),
                )
                .replace("[A, DIRECT]", group);
            for target in ["A", "G"] {
                let rules = |earlier: &str| {
                    text.replace("'MATCH,G'", &format!("'{earlier}','MATCH,{target}'"))
                };
                let terminal = format!("MATCH,{target}");
                // Mihomo would send these datagrams directly. The profile still
                // renders, with UDP explicitly rejected right before MATCH.
                for earlier in ["DST-PORT,53,REJECT", "NETWORK,TCP,DIRECT", "NETWORK,UDP,B"] {
                    let candidate = bound(&rules(earlier))?;
                    assert_eq!(candidate.audit_fallback(), Ok(()));
                    assert!(candidate.audit_routes().is_ok());
                    let translated = &candidate.managed.0;
                    assert_eq!(
                        rule_lines(&translated.source),
                        [
                            earlier,
                            crate::singbox::fallback::UDP_GUARD,
                            terminal.as_str()
                        ]
                    );
                    assert!(translated
                        .report
                        .diagnostics
                        .contains(&crate::singbox::fallback::udp_guard_diagnostic()));
                    assert_eq!(
                        translated.output.pointer("/route/final"),
                        Some(&json!(target))
                    );
                }
                for earlier in ["NETWORK,UDP,REJECT", "NETWORK,UDP,DIRECT"] {
                    let candidate = bound(&rules(earlier))?;
                    assert!(candidate.audit_routes().is_ok());
                    let translated = &candidate.managed.0;
                    assert_eq!(rule_lines(&translated.source), [earlier, terminal.as_str()]);
                    assert!(!translated
                        .report
                        .diagnostics
                        .contains(&crate::singbox::fallback::udp_guard_diagnostic()));
                    assert_eq!(
                        translated.output.pointer("/route/final"),
                        Some(&json!(target))
                    );
                }
            }
        }
        Ok(())
    }

    #[test]
    fn socks_udp_is_opt_in_and_checked_after_rendering() -> Result<(), PathIssue> {
        for (setting, enabled) in [("", false), ("UDP: false,", false), ("udp: true,", true)] {
            for hop in ["A", "G"] {
                let text = SOURCE
                    .replace(", udp: true", "")
                    .replace("name: A,", &format!("name: A, {setting}"))
                    .replace(
                        "'MATCH,G'",
                        &format!("'DST-PORT,1234,{hop}', 'MATCH,REJECT'"),
                    );
                let mut candidate = bound(&text)?;
                candidate.audit_paths(&[])?;
                let node = candidate
                    .managed
                    .0
                    .output
                    .pointer_mut("/outbounds/2")
                    .and_then(Json::as_object_mut)
                    .ok_or(PathIssue::Graph)?;
                if enabled {
                    assert!(!node.contains_key("network"));
                    node.insert("network".to_owned(), json!("tcp"));
                } else {
                    assert_eq!(node.remove("network"), Some(json!("tcp")));
                }
                assert_eq!(
                    candidate.audit_paths(&[]).err(),
                    Some(PathIssue::Proxy(0, ImpactCode::ProtectionLost))
                );
            }
        }
        Ok(())
    }

    #[test]
    fn shadowsocks_datagrams_require_source_permission_even_through_a_selector(
    ) -> Result<(), PathIssue> {
        for (setting, enabled) in [("", false), ("udp: false,", false), ("udp: true,", true)] {
            for target in ["A", "G"] {
                let text = SOURCE.replace(", udp: true", "").replace("[A, DIRECT]", "[A]")
                    .replace("type: socks5, server: a.invalid", &format!("type: ss, cipher: aes-128-gcm, password: sample, {setting} server: a.invalid"))
                    .replace(", dialer-proxy: B", "")
                    .replace("'MATCH,G'", &format!("'DST-PORT,1234,{target}', 'MATCH,REJECT'"));
                let mut rules = bound(&text)?;
                rules.audit_paths(&[])?;
                rules.audit_routes().map_err(|_error| PathIssue::Graph)?;
                let output = &mut rules.managed.0.output;
                assert_eq!(
                    output.pointer("/route/rules/3/network"),
                    (!enabled).then(|| json!(["tcp"])).as_ref()
                );
                let node = output
                    .pointer_mut("/outbounds/2")
                    .and_then(Json::as_object_mut)
                    .ok_or(PathIssue::Graph)?;
                if enabled {
                    assert!(!node.contains_key("network"));
                    node.insert("network".to_owned(), json!("tcp"));
                } else {
                    assert_eq!(node.remove("network"), Some(json!("tcp")));
                }
                assert_eq!(
                    rules.audit_paths(&[]).err(),
                    Some(PathIssue::Proxy(0, ImpactCode::ProtectionLost))
                );
            }
        }
        Ok(())
    }

    #[test]
    fn vmess_alter_id_survives_top_level_inline_and_file_sources() -> Result<(), PathIssue> {
        let head = SOURCE.split_once("proxies:").ok_or(PathIssue::Graph)?.0;
        for (field, expected) in [
            ("alterId: 8", Some(8)),
            ("alterId: 0", Some(0)),
            ("alterId: 8, alter-id: 0", None),
            ("alterId: 8, ALTERID: 0", None),
            ("alterId: 8, x-variants: {sing-box: {alterId: 4}}", Some(4)),
        ] {
            let node = format!("{{name: A, type: vmess, uuid: 00000000-0000-4000-8000-000000000001, cipher: auto, server: 127.0.0.1, port: 1234, udp: true, {field}}}");
            let group = "proxy-groups: [{name: G, type: select, use: [P]}]";
            let cases = [
                (format!("proxies: [{node}]\nproxy-groups: [{{name: G, type: select, proxies: [A]}}]"), vec![], false),
                (format!("proxy-providers: {{P: {{type: inline, payload: [{node}]}}}}\n{group}"), vec![], true),
                (format!("proxy-providers: {{P: {{type: file, path: ./list.yaml}}}}\n{group}"), vec![("P".to_owned(), format!("proxies: [{node}]").into_bytes())], true),
            ];
            for (text, files, provider) in cases {
                use crate::managed::{AuditIssue, ProviderNode};
                let result = with_providers(
                    &format!("{head}{text}\nrules: ['MATCH,G']\n"),
                    Providers {
                        proxies: files,
                        ..Providers::default()
                    },
                );
                let Some(value) = expected else {
                    assert!(result.is_err());
                    continue;
                };
                let mut candidate = result?;
                candidate.audit_paths(&[])?;
                let outbound = candidate
                    .managed
                    .0
                    .output
                    .get_mut("outbounds")
                    .and_then(Json::as_array_mut)
                    .and_then(|nodes| {
                        nodes
                            .iter_mut()
                            .find(|node| node.get("tag") == Some(&json!("A")))
                    })
                    .and_then(Json::as_object_mut)
                    .ok_or(PathIssue::Graph)?;
                assert_eq!(
                    outbound.get("alter_id").map_or(Some(0), Json::as_u64),
                    Some(value)
                );
                outbound.insert("alter_id".to_owned(), json!(value + 1));
                let code = ImpactCode::ProtectionLost;
                let issue = if provider {
                    AuditIssue::Provider(
                        ProviderNode {
                            provider: 0,
                            member: 0,
                        },
                        code,
                    )
                } else {
                    AuditIssue::Path(PathIssue::Proxy(0, code))
                };
                assert_eq!(candidate.finish(&[]).err(), Some(issue));
            }
        }
        Ok(())
    }

    #[test]
    fn findings_after_the_udp_guard_keep_the_user_rule_numbers() -> Result<(), PathIssue> {
        let text = SOURCE
            .replace(", udp: true", "")
            .replace("'MATCH,G'", "'MATCH,missing'");
        let guarded = bound(
            &SOURCE
                .replace(", udp: true", "")
                .replace("'MATCH,G'", "'DOMAIN,a.test,REJECT','MATCH,G'"),
        )?;
        assert_eq!(guarded.managed.0.udp_guard, Some(1));
        let spans = guarded.audit_routes().map_err(|_issue| PathIssue::Graph)?;
        assert!(
            spans.iter().all(|span| span.source.end <= 2),
            "{:?}",
            spans.iter().map(|s| s.source.clone()).collect::<Vec<_>>()
        );
        let candidate = bound(&text)?;
        assert_eq!(candidate.managed.0.udp_guard, Some(0));
        assert_eq!(
            candidate.audit_routes().err(),
            Some(crate::singbox::routes::RouteIssue {
                source: 0,
                code: ImpactCode::RuleTargetLost,
            })
        );
        Ok(())
    }

    #[test]
    fn datagram_protocols_keep_udp_at_the_terminal_route() -> Result<(), PathIssue> {
        for node in [
            "{name: A, type: hysteria2, server: a.invalid, port: 1234, password: fixture}",
            "{name: A, type: tuic, server: a.invalid, port: 1234, uuid: 00000000-0000-4000-8000-000000000001, password: fixture}",
        ] {
            let text = SOURCE
                .replace(
                    "{name: A, type: socks5, server: a.invalid, port: 1234, udp: true, dialer-proxy: B}",
                    node,
                )
                .replace("[A, DIRECT]", "[A]");
            for target in ["A", "G"] {
                let candidate = bound(&text.replace("MATCH,G", &format!("MATCH,{target}")))?;
                assert_eq!(candidate.audit_fallback(), Ok(()), "{node}");
                assert!(candidate.audit_routes().is_ok(), "{node}");
                assert_eq!(
                    rule_lines(&candidate.managed.0.source),
                    [format!("MATCH,{target}").as_str()]
                );
            }
        }
        Ok(())
    }

    #[test]
    fn tunneled_datagrams_require_explicit_permission_after_variant_replay() -> Result<(), PathIssue>
    {
        for protocol in [
            "vmess, uuid: 00000000-0000-4000-8000-000000000001, alterId: 0, cipher: auto",
            "vless, uuid: 00000000-0000-4000-8000-000000000001",
            "trojan, password: fixture, sni: sample.invalid",
        ] {
            for (udp, enabled) in [
                ("", false),
                (", udp: false", false),
                (", udp: true", true),
                (", udp: true, x-variants: {sing-box: {udp: false}}", false),
                (", udp: false, x-variants: {sing-box: {udp: true}}", true),
            ] {
                let text = SOURCE
                    .replace("[A, DIRECT]", "[A]")
                    .replace(", udp: true, dialer-proxy: B", udp)
                    .replacen("type: socks5", &format!("type: {protocol}"), 1);
                for target in ["A", "G"] {
                    let terminal = bound(&text.replace("MATCH,G", &format!("MATCH,{target}")))?;
                    terminal.audit_paths(&[])?;
                    assert_eq!(terminal.audit_fallback(), Ok(()), "{protocol} {udp}");
                    assert_eq!(
                        rule_lines(&terminal.managed.0.source)
                            .contains(&crate::singbox::fallback::UDP_GUARD),
                        !enabled,
                        "{protocol} {udp}"
                    );
                    let mut rules = bound(&text.replace(
                        "'MATCH,G'",
                        &format!("'DST-PORT,1234,{target}', 'MATCH,REJECT'"),
                    ))?;
                    rules.audit_paths(&[])?;
                    rules.audit_routes().map_err(|_error| PathIssue::Graph)?;
                    let output = &mut rules.managed.0.output;
                    assert_eq!(
                        output.pointer("/route/rules/3/network"),
                        (!enabled).then(|| json!(["tcp"])).as_ref()
                    );
                    let node = output
                        .pointer_mut("/outbounds/2")
                        .and_then(Json::as_object_mut)
                        .ok_or(PathIssue::Graph)?;
                    if enabled {
                        node.insert("network".to_owned(), json!("tcp"));
                    } else {
                        assert_eq!(node.remove("network"), Some(json!("tcp")));
                    }
                    assert_eq!(
                        rules.audit_paths(&[]).err(),
                        Some(PathIssue::Proxy(0, ImpactCode::ProtectionLost))
                    );
                }
            }
        }
        Ok(())
    }

    #[test]
    fn tcp_only_destinations_leave_udp_to_the_remaining_rules() -> Result<(), PathIssue> {
        let source = SOURCE
            .replace(", udp: true", "")
            .replace("[A, DIRECT]", "[A, B]")
            .replace("name: B, type: socks5", "name: B, type: http")
            .replace(
                "'MATCH,G'",
                "'DST-PORT,1234,G','DST-PORT,8080,B','NETWORK,UDP,A','MATCH,DIRECT'",
            );
        let mut candidate = bound(&source)?;
        candidate.audit_paths(&[])?;
        let routes = candidate
            .audit_routes()
            .map_err(|_issue| PathIssue::Graph)?;
        assert_eq!(routes.len(), 3);
        let output = &mut candidate.managed.0.output;
        assert_eq!(output.pointer("/route/final"), Some(&json!("DIRECT")));
        for (at, target, port) in [(3, "G", 1234), (4, "B", 8080)] {
            assert_eq!(
                output.pointer(&format!("/route/rules/{at}")),
                Some(&json!({"network":["tcp"],"outbound":target,"port":[port]}))
            );
        }
        assert_eq!(
            output.pointer("/route/rules/5"),
            Some(&json!({
                "type":"logical", "mode":"and", "outbound":"A",
                "rules":[{"network":["tcp"]}, {"network":["udp"]}]
            }))
        );
        output
            .pointer_mut("/route/rules/3")
            .and_then(Json::as_object_mut)
            .ok_or(PathIssue::Graph)?
            .remove("network");
        assert_eq!(
            candidate.audit_routes().err().map(|issue| issue.source),
            Some(0)
        );
        Ok(())
    }

    #[test]
    fn changing_udp_capability_blocks_only_rules_that_depend_on_it() -> Result<(), PathIssue> {
        let source = SOURCE.replace(", udp: true", "").replace(
            "proxy-groups: [",
            "proxy-groups: [{type: select, name: H, proxies: [G]}, ",
        );
        for group in ["G", "H"] {
            let text = source.replace(
                "'MATCH,G'",
                &format!("'DST-PORT,1234,DIRECT','DST-PORT,1235,{group}','MATCH,REJECT'"),
            );
            assert_eq!(
                bound(&text)?.audit_routes().err(),
                Some(crate::singbox::routes::RouteIssue {
                    source: 1,
                    code: ImpactCode::ProtectionLost,
                })
            );
            for valid in [
                text.replace("DST-PORT,1235", "NETWORK,TCP"),
                text.replace("name: A,", "name: A, udp: true,"),
                text.replace("[A, DIRECT]", "[A, B]"),
            ] {
                assert!(bound(&valid)?.audit_routes().is_ok());
            }
        }
        Ok(())
    }

    #[test]
    fn pending_signal_keeps_both_generations_and_refuses_reused_credentials(
    ) -> Result<(), PathIssue> {
        use crate::managed::PendingSignal;
        use std::sync::Arc;
        let audit = |source| {
            bound(source)?
                .finish(&[])
                .map_err(|_error| PathIssue::Graph)
        };
        let old = Arc::new(audit(SOURCE)?);
        let new = audit(&SOURCE.replace("MATCH,G", "MATCH,REJECT"))?;
        let secret = "1234567890abcdef1234567890abcdef";
        assert!(PendingSignal::prepare(Arc::clone(&old), &old, secret).is_none());
        let original = old.host().ok_or(PathIssue::Graph)?.secret;
        assert!(PendingSignal::prepare(Arc::clone(&old), &new, original).is_none());
        let pending =
            PendingSignal::prepare(Arc::clone(&old), &new, secret).ok_or(PathIssue::Graph)?;
        assert!(pending.previous().bytes() == old.bytes());
        assert!(pending.next().host().ok_or(PathIssue::Graph)?.secret == secret);
        assert!(pending.next().bytes() != new.bytes());
        assert_eq!(pending.next().effective_output(), new.effective_output());
        Ok(())
    }

    #[test]
    fn database_is_owned_by_the_profile_and_cannot_appear_or_disappear_on_hup(
    ) -> Result<(), PathIssue> {
        use crate::managed::{AuditIssue, PendingSignal};
        use std::sync::Arc;
        let source = format!("{SOURCE}dns: {{enable: true, enhanced-mode: fake-ip, nameserver: ['127.0.0.1:1153']}}\n");
        let audit = |text: &str| {
            bound(text)?
                .finish(&[])
                .map(Arc::new)
                .map_err(|_issue| PathIssue::Graph)
        };
        let persistent = audit(&source)?;
        let transient = audit(&format!("{source}profile: {{store-fake-ip: false}}\n"))?;
        let secret = "1234567890abcdef1234567890abcdef";
        assert!(persistent.fake_ip_database().is_some());
        assert!(transient.fake_ip_database().is_none());
        let different_pool = |range: &str| {
            source.replace(
                "enable: true,",
                &format!("enable: true, fake-ip-range: '{range}',"),
            )
        };
        assert_eq!(
            persistent.fake_ip_database(),
            audit(&different_pool("198.18.0.1/16"))?.fake_ip_database()
        );
        for policy in [
            source.replace("127.0.0.1:1153", "127.0.0.1:2153"),
            source.replace(
                "enable: true,",
                "enable: true, fake-ip-filter: ['+.example.org'],",
            ),
        ] {
            let changed = audit(&policy)?;
            assert_eq!(persistent.fake_ip_database(), changed.fake_ip_database());
            assert_ne!(persistent.effective_output(), changed.effective_output());
        }
        for range in ["198.19.0.1/16", "198.18.0.1/17"] {
            let text = different_pool(range);
            let changed = audit(&text)?;
            assert_ne!(persistent.fake_ip_database(), changed.fake_ip_database());
            assert!(PendingSignal::prepare(Arc::clone(&persistent), &changed, secret).is_none());
            let without_store = audit(&format!("{text}profile: {{store-fake-ip: false}}\n"))?;
            assert!(
                PendingSignal::prepare(Arc::clone(&transient), &without_store, secret).is_none()
            );
        }
        assert!(PendingSignal::prepare(Arc::clone(&persistent), &transient, secret).is_none());
        assert!(PendingSignal::prepare(transient, &persistent, secret).is_none());
        let next = audit(&source.replace("MATCH,G", "MATCH,REJECT"))?;
        let pair = PendingSignal::prepare(persistent, &next, secret).ok_or(PathIssue::Graph)?;
        assert_eq!(
            pair.previous().fake_ip_database(),
            pair.next().fake_ip_database()
        );
        for key in ["path", "enabled", "store_fakeip", "cache_id"] {
            let mut modified = bound(&source)?;
            *modified
                .managed
                .0
                .output
                .pointer_mut(&format!("/experimental/cache_file/{key}"))
                .ok_or(PathIssue::Graph)? = json!("other");
            assert_eq!(
                modified.finish(&[]).err(),
                Some(AuditIssue::UnboundResource)
            );
        }
        Ok(())
    }

    #[test]
    fn shadow_tls_binds_one_private_transport_and_checks_its_dialer() -> Result<(), PathIssue> {
        let text = SOURCE.replace("type: socks5, server: a.invalid, port: 1234, udp: true, dialer-proxy: B",
            "type: ss, server: a.invalid, port: 1234, cipher: aes-128-gcm, password: sample, plugin: shadow-tls, plugin-opts: {host: example.invalid, password: inner, version: 3}");
        let paths = bound(&text)?.audit_paths(&[])?;
        let Some(Location::Outbound(inner)) = paths.transports.get(&0) else {
            return Err(PathIssue::Graph);
        };
        assert_eq!(paths.transports.len(), 1);
        for (field, value) in [
            ("type", json!("http")),
            ("server", json!("wrong.invalid")),
            ("server_port", json!(1235)),
            ("tls/enabled", json!(false)),
            ("version", json!(2)),
            ("password", json!("other")),
        ] {
            let mut candidate = bound(&text)?;
            *candidate
                .managed
                .0
                .output
                .pointer_mut(&format!("/outbounds/{inner}/{field}"))
                .ok_or(PathIssue::Graph)? = value;
            assert!(candidate.audit_paths(&[]).is_err());
        }
        let mut missing = bound(&text)?;
        missing
            .managed
            .0
            .output
            .get_mut("outbounds")
            .and_then(Json::as_array_mut)
            .ok_or(PathIssue::Graph)?
            .remove(*inner);
        assert!(missing.audit_paths(&[]).is_err());
        let conflict = text.replace("name: B", "name: A/shadowtls");
        assert!(bound(&conflict).and_then(|c| c.audit_paths(&[])).is_err());
        let chained = text.replace("type: ss,", "type: ss, dialer-proxy: B,");
        let mut candidate = bound(&chained)?;
        assert_eq!(
            candidate.audit_paths(&[]).err(),
            Some(PathIssue::Proxy(0, ImpactCode::DialerLost))
        );
        candidate
            .managed
            .0
            .output
            .pointer_mut(&format!("/outbounds/{inner}"))
            .and_then(Json::as_object_mut)
            .ok_or(PathIssue::Graph)?
            .insert("detour".to_owned(), json!("B"));
        candidate.audit_paths(&[])?;
        Ok(())
    }

    #[test]
    fn omitted_builtin_direct_requires_an_unconstrained_literal_address() -> Result<(), PathIssue> {
        let text = SOURCE
            .replace("a.invalid", "127.0.0.1")
            .replace("dialer-proxy: B", "dialer-proxy: DIRECT")
            .replace("type: socks5, server: 127", "type: http, server: 127");
        let candidate = bound(&text)?;
        candidate.audit_paths(&[])?;
        assert!(candidate
            .report()
            .diagnostics
            .iter()
            .any(|item| item.kind == crate::render::DiagKind::FieldDropped));
        for blocked in [
            text.replace("127.0.0.1,", "a.invalid,"),
            text.replace("dialer-proxy:", "routing-mark: 12, dialer-proxy:"),
            text.replace("dialer-proxy:", "interface-name: eth0, dialer-proxy:"),
            format!("{text}routing-mark: 12\n"),
            format!("{text}dns: {{enable: true, nameserver: [127.0.0.1]}}\n"),
            text.replace("dialer-proxy: DIRECT", "dialer-proxy: absent"),
        ] {
            assert_eq!(
                bound(&blocked)?.audit_paths(&[]).err(),
                Some(PathIssue::Proxy(0, ImpactCode::DialerLost))
            );
        }
        assert!(bound(&text.replace("name: B", "name: DIRECT")).is_err());
        Ok(())
    }

    #[test]
    fn target_patch_preserves_source_identity_and_requires_the_exact_destination(
    ) -> Result<(), PathIssue> {
        let with_patch = |patch: &str| {
            SOURCE.replace(
                "port: 1234",
                &format!("port: 1234, x-variants: {{sing-box: {{{patch}}}}}"),
            )
        };
        for (patch, field, wrong) in [
            ("port: 55555", "server_port", json!(1234)),
            ("server: new.invalid", "server", json!("elsewhere.invalid")),
            (
                "port: 55555, server: new.invalid",
                "detour",
                json!("DIRECT"),
            ),
        ] {
            let mut candidate = bound(&with_patch(patch))?;
            let paths = candidate.audit_paths(&[])?;
            assert_eq!(paths.proxies.first(), Some(&Some(Location::Outbound(2))));
            assert_eq!(
                candidate
                    .managed
                    .0
                    .source
                    .get("proxies")
                    .and_then(|v| v.get(0))
                    .and_then(|v| v.get("port"))
                    .and_then(Yaml::as_u64),
                Some(1234)
            );
            *candidate
                .managed
                .0
                .output
                .pointer_mut(&format!("/outbounds/2/{field}"))
                .ok_or(PathIssue::Graph)? = wrong;
            assert!(candidate.audit_paths(&[]).is_err());
        }
        for bad in [
            "name: renamed",
            "dialer-proxy: DIRECT",
            "port: null",
            "type: direct",
            "type: x-native",
        ] {
            assert!(bound(&with_patch(bad))
                .and_then(|c| c.audit_paths(&[]))
                .is_err());
        }
        let own = SOURCE.replace(
            "port: 1234",
            "port: 1234, x-origin: sing-box, x-variants: {clash: {port: 55555}}",
        );
        bound(&own)?.audit_paths(&[])?;
        bound(SOURCE)?.audit_paths(&[])?;
        Ok(())
    }

    fn recorded(
        source: &str,
        pairs: &[Selection<'_>],
    ) -> Result<Vec<crate::managed::VerifiedSelection>, PathIssue> {
        bound(source)?
            .finish(&[])
            .map_err(|_issue| PathIssue::Graph)?
            .record_selections(pairs)
    }

    fn selected(member: &str, origin: SelectionOrigin) -> Selection<'_> {
        Selection {
            group: "G",
            member,
            origin,
        }
    }

    #[test]
    fn offline_replay_reissues_choices_only_for_the_exact_delivery() -> Result<(), PathIssue> {
        let pairs = [selected("DIRECT", SelectionOrigin::Manual)];
        let prior = recorded(SOURCE, &pairs)?;
        let secret = "1234567890abcdef1234567890abcdef";
        let live = bound(SOURCE)?
            .finish(&prior)
            .and_then(|template| template.rotate_controller(secret))
            .map_err(|_issue| PathIssue::Graph)?;
        let (replayed, choices) = bound(SOURCE)?
            .replay(&pairs, secret, live.bytes())
            .map_err(|_issue| PathIssue::Graph)?;
        assert!(choices == prior && replayed.bytes() == live.bytes());
        assert!(bound(SOURCE)?.replay(&[], secret, live.bytes()).is_err());
        assert!(bound(SOURCE)?
            .replay(&pairs, "0123456789abcdef0123456789abcdef", live.bytes())
            .is_err());
        let changed = SOURCE.replace("b.invalid", "other.invalid");
        assert!(bound(&changed)?
            .replay(&pairs, secret, live.bytes())
            .is_err());
        let lost = [selected("missing", SelectionOrigin::Manual)];
        assert!(bound(SOURCE)?.replay(&lost, secret, live.bytes()).is_err());
        Ok(())
    }

    #[test]
    fn readback_must_cover_audited_groups_and_their_delivered_choices() -> Result<(), PathIssue> {
        let audit = bound(SOURCE)?
            .finish(&[])
            .map_err(|_issue| PathIssue::Graph)?;
        let host = audit.host().ok_or(PathIssue::Graph)?;
        assert_eq!(host.controller_port, 19090);
        let new_secret = "1234567890abcdef1234567890abcdef";
        let rotated = audit
            .rotate_controller(new_secret)
            .map_err(|_issue| PathIssue::Graph)?;
        let new_host = rotated.host().ok_or(PathIssue::Graph)?;
        assert!(host.secret != new_host.secret && new_host.secret == new_secret);
        let config: Json =
            serde_json::from_slice(rotated.bytes()).map_err(|_e| PathIssue::Graph)?;
        let mut proxies = serde_json::Map::new();
        for item in config
            .get("outbounds")
            .and_then(Json::as_array)
            .ok_or(PathIssue::Graph)?
        {
            if item.get("type").and_then(Json::as_str) == Some("selector") {
                let name = item
                    .get("tag")
                    .and_then(Json::as_str)
                    .ok_or(PathIssue::Graph)?;
                proxies.insert(
                    name.to_owned(),
                    json!({"name":name,"type":"Selector","all":item.get("outbounds"),
                    "now":item.get("default").or_else(||item.pointer("/outbounds/0"))}),
                );
            }
        }
        let live = json!({"proxies":proxies});
        let check = |value: &Json| rotated.confirms_initial_groups(value.to_string().as_bytes());
        assert!(check(&live));
        for (path, value) in [
            ("/proxies/GLOBAL/type", json!("Fallback")),
            ("/proxies/G", Json::Null),
            ("/proxies/G/now", json!("DIRECT")),
            ("/proxies/G/name", json!("wrong")),
            ("/proxies/G/all", json!(["A", "A"])),
            ("/proxies/G/all", json!(["A", "B"])),
        ] {
            let mut changed = live.clone();
            *changed.pointer_mut(path).ok_or(PathIssue::Graph)? = value;
            assert!(!check(&changed));
        }
        let mut changed = bound(SOURCE)?;
        *changed
            .managed
            .0
            .output
            .pointer_mut("/experimental/clash_api/external_controller")
            .ok_or(PathIssue::Graph)? = json!("127.0.0.1:19091");
        assert!(changed.finish(&[]).is_err());
        Ok(())
    }

    #[test]
    fn fresh_profile_must_prove_remembered_member_before_first_use() -> Result<(), PathIssue> {
        let (audit, choices) = bound(SOURCE)?
            .finish_profile(Some((Some("G"), "DIRECT")))
            .map_err(|_audit| PathIssue::Graph)?;
        let pair = choices.first().ok_or(PathIssue::Graph)?.pair();
        assert_eq!((pair.group, pair.member), ("G", "DIRECT"));
        assert!(matches!(pair.origin, SelectionOrigin::Remembered));
        let replay = bound(SOURCE)?
            .finish(&choices)
            .map_err(|_audit| PathIssue::Graph)?;
        assert!(audit.bytes() == replay.bytes());
        let (inferred, _) = bound(SOURCE)?
            .finish_profile(Some((None, "DIRECT")))
            .map_err(|_audit| PathIssue::Graph)?;
        assert!(audit.bytes() == inferred.bytes());
        let ambiguous = SOURCE.replace(
            "[{type: select",
            "[{type: select, name: Other, proxies: [DIRECT]}, {type: select",
        );
        assert!(bound(&ambiguous)?
            .finish_profile(Some((None, "DIRECT")))
            .is_err());
        for missing in [(Some("G"), "B"), (Some("other"), "DIRECT"), (None, "B")] {
            assert!(bound(SOURCE)?.finish_profile(Some(missing)).is_err());
        }
        Ok(())
    }

    const BUNDLED_SAMPLE: &str = r#"{"proxies":{
            "GLOBAL":{"name":"GLOBAL","type":"Selector","provider-name":"","dialer-proxy":"","all":["DIRECT","G"],"now":"G"},
            "G":{"name":"G","type":"Selector","provider-name":"","dialer-proxy":"","all":["A","DIRECT"],"now":"A"},
            "A":{"name":"A","type":"Socks5","provider-name":"","dialer-proxy":"B"},
            "B":{"name":"B","type":"Socks5","provider-name":"","dialer-proxy":""},
            "DIRECT":{"name":"DIRECT","type":"Direct","provider-name":"","dialer-proxy":""}}}"#;

    #[test]
    fn bundled_device_switch_survives_stop_start_and_refresh() -> Result<(), PathIssue> {
        use crate::{
            control::Mode,
            managed::{device_only_source, BundledSelections},
            mihomo::Choices,
        };
        let source = format!("{SOURCE}port: 17891\nsocks-port: 17892\ntun: {{enable: false, strict-route: true, dns-hijack: ['any:53','tcp://any:53']}}\n");
        let choices = Choices::read(&source, BUNDLED_SAMPLE.as_bytes(), br#"{"providers":{}}"#)
            .ok_or(PathIssue::Graph)?;
        let live = BundledSelections::bind("a", &source, Mode::Rule, choices.into())
            .and_then(|s| s.into_private_tun(None))
            .ok_or(PathIssue::Graph)?;
        let (switch, pins) = bound(&live.target_source())?
            .finish_bundled(&live)
            .map_err(|_issue| PathIssue::Graph)?;
        let device = switch.private_tun().ok_or(PathIssue::Graph)?;
        drop(live);
        let fresh = device_only_source(&source).ok_or(PathIssue::Graph)?;
        let (restart, _) = bound(&fresh)?
            .finish_profile(None)
            .map_err(|_issue| PathIssue::Graph)?;
        assert!(restart.private_tun() == Some(device));
        let updated = source.replace("17890", "17990");
        let refresh = device_only_source(&updated).ok_or(PathIssue::Graph)?;
        let audited = bound(&refresh)?
            .finish(&pins)
            .map_err(|_issue| PathIssue::Graph)?;
        assert!(audited.private_tun() == Some(device));
        assert_eq!(switch.bytes(), audited.bytes());
        assert!(device_only_source(&format!(
            "{updated}listeners: [{{type: mixed, port: 1080}}]\n"
        ))
        .is_none());
        Ok(())
    }

    #[test]
    fn bundled_device_switch_from_hosted_requires_the_observed_plan() -> Result<(), PathIssue> {
        use crate::{
            control::Mode,
            managed::{BundledSelections, TunPlan},
            mihomo::Choices,
            Platform,
        };
        let source = format!("{SOURCE}tun: {{enable: true, strict-route: true, dns-hijack: ['udp://any:53','tcp://any:53']}}\n");
        let bind = || {
            let choices =
                Choices::read(&source, BUNDLED_SAMPLE.as_bytes(), br#"{"providers":{}}"#)?;
            BundledSelections::bind("a", &source, Mode::Global, choices.into())
        };
        let os = Platform::Windows;
        let (mut plan, ports) =
            TunPlan::from_bundled(source.as_bytes(), os, None).ok_or(PathIssue::Graph)?;
        assert!(TunPlan::from_bundled(ports.closed(), os, None).is_none());
        assert!(bind().and_then(|s| s.into_private_tun(None)).is_none());
        let projected = bind()
            .and_then(|s| s.into_hosted_tun(os, &plan, None))
            .ok_or(PathIssue::Graph)?;
        let (audit, pins) = bound(&projected.target_source())?
            .finish_bundled(&projected)
            .map_err(|_issue| PathIssue::Graph)?;
        let target = audit.private_tun().ok_or(PathIssue::Graph)?;
        assert_ne!(target.ipv4, plan.ipv4);
        assert_eq!(target.controller, plan.controller);
        assert_eq!(audit.modes().initial(), Mode::Global.as_str());
        assert_eq!(pins.len(), 2);
        plan.controller.set_port(9091);
        assert!(bind()
            .and_then(|s| s.into_hosted_tun(os, &plan, None))
            .is_none());
        Ok(())
    }

    #[test]
    fn bundled_device_switch_binds_closed_ports_and_live_paths() -> Result<(), PathIssue> {
        use crate::{control::Mode, managed::BundledSelections, mihomo::Choices};
        let ordinary = format!("{SOURCE}tun: {{enable: false, strict-route: true, dns-hijack: ['any:53','tcp://any:53']}}\n");
        let body = BUNDLED_SAMPLE;
        let bind = |doc: &str, sample: &str| {
            let choices = Choices::read(doc, sample.as_bytes(), br#"{"providers":{}}"#)?;
            BundledSelections::bind("a", doc, Mode::Global, choices.into())
        };
        let original = bind(&ordinary, body).ok_or(PathIssue::Graph)?;
        let projected = bind(&ordinary, body)
            .and_then(|live| live.into_private_tun(None))
            .ok_or(PathIssue::Graph)?;
        let target = projected.target_source();
        assert_ne!(original.revision(), projected.revision());
        assert!(bound(&target)?.finish_bundled(&original).is_err());
        assert!(bound(&ordinary)?.finish_bundled(&projected).is_err());
        assert!(bound(&target.replace("MATCH,G", "MATCH,DIRECT"))?
            .finish_bundled(&projected)
            .is_err());
        let (audit, selected) = bound(&target)?
            .finish_bundled(&projected)
            .map_err(|_issue| PathIssue::Graph)?;
        assert!(audit.private_tun().is_some_and(|tun| tun.strict_route));
        assert_eq!(audit.modes().initial(), Mode::Global.as_str());
        assert_eq!(selected.len(), 2);
        assert!(selected
            .iter()
            .any(|s| s.pair().group == "G" && s.pair().member == "A"));
        for rejected in [
            ordinary.replace("strict-route: true", "strict-route: false"),
            ordinary.replace("enable: false", "enable: true"),
            format!("{ordinary}allow-lan: true\n"),
            format!("{ordinary}listeners: [{{type: mixed, port: 1080}}]\n"),
        ] {
            assert!(bind(&rejected, body)
                .and_then(|s| s.into_private_tun(None))
                .is_none());
        }
        Ok(())
    }

    #[test]
    fn bundled_device_switch_removes_only_isolated_host_diagnostics() -> Result<(), PathIssue> {
        use crate::{
            control::Mode,
            managed::BundledSelections,
            mihomo::{Choices, SpeedTest},
        };
        let group = "{name: ZEPHYR-SPEED-TEST, type: select, include-all: true, exclude-type: 'Direct|Compatible|Pass', proxies: [REJECT], hidden: true, x-zephyr-owner: host}";
        let ordinary = SOURCE.replace("proxy-groups: [", &format!("proxy-groups: [{group}, "));
        let source = format!("{ordinary}tun: {{enable: false, strict-route: true, dns-hijack: ['any:53','tcp://any:53']}}\nlisteners: [{{name: zephyr-speed-test, type: mixed, listen: 127.0.0.1, port: 12345, proxy: ZEPHYR-SPEED-TEST, udp: false, users: [{{username: user, password: private}}]}}]\n");
        let proof = SpeedTest {
            owner: "host",
            username: "user",
            password: crate::test_fixtures::SPEED_TEST_PASSWORD,
            port: 12345,
        };
        let sample = BUNDLED_SAMPLE.replace(r#""GLOBAL":{"#,
            r#""ZEPHYR-SPEED-TEST":{"name":"ZEPHYR-SPEED-TEST","type":"Selector","provider-name":"","dialer-proxy":"","all":["A"],"now":"A"},"GLOBAL":{"#);
        let project = |doc: &str, response: &str| {
            let choices = Choices::read(doc, response.as_bytes(), br#"{"providers":{}}"#)?;
            BundledSelections::bind("a", doc, Mode::Rule, choices.into())?
                .into_private_tun(Some(&proof))
        };
        let verified = project(&source, &sample).ok_or(PathIssue::Graph)?;
        let target = verified.target_source();
        assert!(!target.contains("ZEPHYR-SPEED-TEST") && !target.contains("private"));
        let (config, pins) = bound(&target)?
            .finish_bundled(&verified)
            .map_err(|_issue| PathIssue::Graph)?;
        assert_eq!(pins.len(), 2);
        assert!(config.private_tun().is_some());
        assert!(project(&source.replace("private", "changed"), &sample).is_none());
        assert!(project(
            &source.replace("MATCH,G", "MATCH,ZEPHYR-SPEED-TEST"),
            &sample
        )
        .is_none());
        assert!(project(
            &source,
            &sample.replace(
                r#""G"],"now":"G""#,
                r#""ZEPHYR-SPEED-TEST"],"now":"ZEPHYR-SPEED-TEST""#
            )
        )
        .is_none());
        Ok(())
    }

    #[test]
    fn bundled_choices_require_same_source_mode_and_complete_dialer_path() -> Result<(), PathIssue>
    {
        use crate::{control::Mode, managed::BundledSelections, mihomo::Choices};
        use std::sync::Arc;
        let body = BUNDLED_SAMPLE;
        let read = |text, sample: &str| {
            Choices::read(text, sample.as_bytes(), br#"{"providers":{}}"#)
                .map(Arc::new)
                .ok_or(PathIssue::Graph)
        };
        let bind = |sample: &str, profile, mode| {
            BundledSelections::bind(profile, SOURCE, mode, read(SOURCE, sample)?)
                .ok_or(PathIssue::Graph)
        };
        let live = bind(body, "a", Mode::Rule)?;
        let (audit, selections) = bound(SOURCE)?
            .finish_bundled(&live)
            .map_err(|_audit| PathIssue::Graph)?;
        assert_eq!(selections.len(), 2);
        assert!(selections
            .iter()
            .any(|s| s.pair().group == "GLOBAL" && s.pair().member == "G"));
        assert!(
            audit.bytes()
                == bound(SOURCE)?
                    .finish(&selections)
                    .map_err(|_audit| PathIssue::Graph)?
                    .bytes()
        );
        assert_eq!(live.target_source().as_ref(), SOURCE);
        for mode in [Mode::Global, Mode::Direct] {
            let patched = bind(body, "a", mode)?;
            assert_ne!(patched.revision(), live.revision());
            assert!(bound(SOURCE)?.finish_bundled(&patched).is_err());
            let target = patched.target_source();
            assert_eq!(crate::mihomo::profile_mode(&target), Some(mode));
            let (delivered, selected) = bound(&target)?
                .finish_bundled(&patched)
                .map_err(|_issue| PathIssue::Graph)?;
            assert_eq!(delivered.modes().initial(), mode.as_str());
            assert_eq!(selected.len(), 2);
            assert!(
                delivered.bytes()
                    == bound(&target)?
                        .finish(&selected)
                        .map_err(|_issue| PathIssue::Graph)?
                        .bytes()
            );
        }
        let changed = SOURCE.replace("b.invalid", "another.invalid");
        assert!(BundledSelections::bind("a", &changed, Mode::Rule, read(SOURCE, body)?).is_none());
        assert!(bound(&changed)?.finish_bundled(&live).is_err());
        for wrong in [
            bind(body, "other", Mode::Rule)?,
            bind(body, "a", Mode::Direct)?,
            bind(
                &body.replace(r#""dialer-proxy":"B""#, r#""dialer-proxy":"DIRECT""#),
                "a",
                Mode::Rule,
            )?,
            bind(&body.replace("Socks5", "Http"), "a", Mode::Rule)?,
        ] {
            assert_ne!(wrong.revision(), live.revision());
            assert!(bound(SOURCE)?.finish_bundled(&wrong).is_err());
        }
        let variant = SOURCE.replace(
            "port: 4321",
            "port: 4321, x-variants: {sing-box: {server: changed.invalid}}",
        );
        let crate::canonical::Projection::Derived { bytes, .. } =
            crate::Mihomo::default().project(crate::Canonical::Text(&variant), None)
        else {
            return Err(PathIssue::Graph);
        };
        let delivered = std::str::from_utf8(&bytes).map_err(|_utf8| PathIssue::Graph)?;
        let selected = BundledSelections::bind("a", &variant, Mode::Rule, read(delivered, body)?)
            .ok_or(PathIssue::Graph)?;
        assert!(bound(&variant)?.finish_bundled(&selected).is_err());
        Ok(())
    }

    #[test]
    fn authenticated_manual_choices_bind_the_complete_current_path() -> Result<(), PathIssue> {
        let audit = bound(SOURCE)?
            .finish(&[])
            .map_err(|_issue| PathIssue::Graph)?;
        let output: Json =
            serde_json::from_slice(audit.bytes()).map_err(|_json| PathIssue::Graph)?;
        let mut groups = serde_json::Map::new();
        for (tag, now) in [("GLOBAL", "G"), ("G", "A")] {
            let node = output
                .get("outbounds")
                .and_then(Json::as_array)
                .ok_or(PathIssue::Graph)?
                .iter()
                .find(|n| n.get("tag").and_then(Json::as_str) == Some(tag))
                .ok_or(PathIssue::Graph)?;
            groups.insert(
                tag.to_owned(),
                json!({"type":"Selector","name":tag,"now":now,"all":node.get("outbounds")}),
            );
        }
        let live = json!({"proxies":groups});
        let body = live.to_string();
        assert!(!audit.confirms_initial_groups(body.as_bytes()));
        assert!(audit.delivered_selections(body.as_bytes()).is_err());
        let choices = audit.read_selections(body.as_bytes())?;
        assert_eq!(choices.len(), 2);
        let restored = bound(SOURCE)?
            .finish(&choices)
            .map_err(|_issue| PathIssue::Graph)?;
        assert!(restored.confirms_initial_groups(body.as_bytes()));
        assert!(restored.delivered_selections(body.as_bytes())? == choices);
        let mut pinned = live.clone();
        pinned
            .pointer_mut("/proxies/G")
            .and_then(Json::as_object_mut)
            .ok_or(PathIssue::Graph)?
            .insert("fixed".into(), json!("A"));
        assert!(restored
            .delivered_selections(pinned.to_string().as_bytes())
            .is_err());
        assert!(bound(&SOURCE.replace("b.invalid", "changed.invalid"))?
            .finish(&choices)
            .is_err());
        for (path, value) in [
            ("/proxies/G/now", json!("unknown")),
            ("/proxies/G/all", json!(["A", "A"])),
            ("/proxies/GLOBAL", Json::Null),
        ] {
            let mut changed = live.clone();
            *changed.pointer_mut(path).ok_or(PathIssue::Graph)? = value;
            assert!(audit
                .read_selections(changed.to_string().as_bytes())
                .is_err());
        }
        let duplicate = body.replacen(
            r#""G":{"#,
            r#""\u0047":{"type":"Selector","name":"G"},"G":{"#,
            1,
        );
        assert_ne!(duplicate, body);
        assert!(restored.read_selections(duplicate.as_bytes()).is_err());
        assert!(!restored.confirms_initial_groups(duplicate.as_bytes()));
        Ok(())
    }

    #[test]
    fn check_compares_current_choices_without_issuing_restoration_receipts() -> Result<(), PathIssue>
    {
        let source = SOURCE.replace("[A, DIRECT]", "[DIRECT, A]");
        let audit = bound(&source)?
            .finish(&[])
            .map_err(|_issue| PathIssue::Graph)?;
        let compare = |now: &str, delay: u32| {
            let body = json!({"proxies":{"G":{"type":"Selector","name":"G","now":now,
                "all":["A","DIRECT","gone"],"history":[{"delay":delay}]}}});
            audit
                .compare_selectors(body.to_string().as_bytes())
                .ok_or(PathIssue::Graph)
        };
        let direct = compare("DIRECT", 1)?;
        assert_eq!(direct.same, 1);
        assert_eq!(direct.changed, 0);
        assert_eq!(direct.revision, compare("DIRECT", 2)?.revision);
        let manual = compare("A", 1)?;
        assert_eq!(manual.changed, 1);
        assert_ne!(manual.revision, direct.revision);
        assert_eq!(compare("gone", 3)?.missing, 1);
        assert!(compare("unexpected", 3)?.unchecked > direct.unchecked);
        assert!(audit.compare_selectors(br#"{"proxies":{}}"#).is_none());
        assert!(audit.compare_selectors(b"invalid").is_none());
        Ok(())
    }

    #[test]
    fn restore_traces_nested_defaults_and_detours_and_checks_profile() -> Result<(), PathIssue> {
        let source = SOURCE.replace(
            "name: G, proxies: [A, DIRECT]",
            "name: G, proxies: [H, DIRECT]}, {type: select, name: H, proxies: [A, DIRECT]",
        );
        let receipt = recorded(&source, &[selected("H", SelectionOrigin::Remembered)])?;
        let lost = Some(crate::managed::AuditIssue::Path(PathIssue::Selection(
            0,
            ImpactCode::SelectionLost,
        )));
        for changed in [
            source.replace("4321", "4322"),
            source.replace("a.invalid", "another.invalid"),
            source.replace(", dialer-proxy: B", ""),
            source.replace("[A, DIRECT]", "[DIRECT, A]"),
        ] {
            assert_eq!(bound(&changed)?.finish(&receipt).err(), lost);
        }
        let mut other = bound(&source)?;
        other.managed.1 = "b".to_owned();
        assert_eq!(other.finish(&receipt).err(), lost);
        let explicit = recorded(
            &source,
            &[
                selected("H", SelectionOrigin::Manual),
                Selection {
                    group: "H",
                    member: "A",
                    origin: SelectionOrigin::Manual,
                },
            ],
        )?;
        assert!(bound(&source.replace("[A, DIRECT]", "[DIRECT, A]"))?
            .finish(&explicit)
            .is_ok());
        Ok(())
    }

    #[test]
    fn only_verified_manual_and_opted_in_choices_become_initial_defaults() -> Result<(), PathIssue>
    {
        for remember in [false, true] {
            let source = format!("{SOURCE}profile: {{store-selected: {remember}}}\n");
            for origin in [
                SelectionOrigin::Remembered,
                SelectionOrigin::Manual,
                SelectionOrigin::Automatic,
            ] {
                let selections = [
                    selected("DIRECT", origin),
                    Selection {
                        group: "GLOBAL",
                        member: "G",
                        origin,
                    },
                ];
                let result = bound(&source)?.finish(&recorded(SOURCE, &selections)?);
                if origin == SelectionOrigin::Remembered && !remember {
                    assert_eq!(
                        result.err(),
                        Some(crate::managed::AuditIssue::Path(PathIssue::Selection(
                            0,
                            ImpactCode::SelectionLost
                        )))
                    );
                    continue;
                }
                let config = result.map_err(|_issue| PathIssue::Graph)?;
                assert_eq!(config.remember_selections(), remember);
                let automatic = origin == SelectionOrigin::Automatic;
                assert_eq!(
                    config.paths().restore,
                    if automatic { vec![] } else { vec![0, 1] }
                );
                let output: Json =
                    serde_json::from_slice(config.bytes()).map_err(|_e| PathIssue::Graph)?;
                let nodes = output
                    .get("outbounds")
                    .and_then(Json::as_array)
                    .ok_or(PathIssue::Graph)?;
                for (tag, initial, restored) in [("G", "A", "DIRECT"), ("GLOBAL", "DIRECT", "G")] {
                    let node = nodes
                        .iter()
                        .find(|v| v.get("tag").and_then(Json::as_str) == Some(tag))
                        .ok_or(PathIssue::Graph)?;
                    let default = node
                        .get("default")
                        .or_else(|| node.pointer("/outbounds/0"))
                        .and_then(Json::as_str);
                    assert_eq!(default, Some(if automatic { initial } else { restored }));
                }
            }
        }
        Ok(())
    }

    #[test]
    fn automatic_observations_are_not_restorable_manual_choices() -> Result<(), PathIssue> {
        let rules = bound(&SOURCE.replace("type: select", "type: url-test"))?;
        let observation = selected("A", SelectionOrigin::Automatic);
        assert!(rules.audit_paths(&[observation])?.restore.is_empty());
        for origin in [SelectionOrigin::Manual, SelectionOrigin::Remembered] {
            assert_eq!(
                rules.audit_paths(&[selected("A", origin)]).err(),
                Some(PathIssue::Selection(0, ImpactCode::SelectionLost))
            );
            assert_eq!(
                bound(SOURCE)?
                    .audit_paths(&[selected("A", origin)])?
                    .restore,
                vec![0]
            );
        }
        assert_eq!(
            bound(SOURCE)?
                .audit_paths(&[
                    selected("A", SelectionOrigin::Manual),
                    selected("DIRECT", SelectionOrigin::Remembered)
                ])
                .err(),
            Some(PathIssue::Selection(1, ImpactCode::SelectionLost))
        );
        Ok(())
    }

    #[test]
    fn maps_actual_tags_and_checks_both_selected_and_remembered_paths() -> Result<(), PathIssue> {
        let rules = bound(SOURCE)?;
        let paths = rules.audit_paths(&[
            selected("A", SelectionOrigin::Manual),
            Selection {
                group: "GLOBAL",
                member: "DIRECT",
                origin: SelectionOrigin::Remembered,
            },
        ])?;
        assert_eq!(paths.restore, vec![0, 1]);
        assert_eq!(paths.groups, vec![Location::Outbound(0)]);
        assert_eq!(
            paths.proxies,
            vec![Some(Location::Outbound(2)), Some(Location::Outbound(3))]
        );
        assert_eq!(
            rules
                .audit_paths(&[selected("B", SelectionOrigin::Manual)])
                .err(),
            Some(PathIssue::Selection(0, ImpactCode::SelectionLost))
        );
        Ok(())
    }

    #[test]
    fn pinned_member_and_implicit_local_members_survive_in_source_order() -> Result<(), PathIssue> {
        for field in ["include-all", "include-all-proxies"] {
            let source = SOURCE.replace(
                "proxies: [A, DIRECT]",
                &format!("{field}: true, proxies: [DIRECT, A], default-selected: B"),
            );
            let mut candidate = bound(&source)?;
            candidate.audit_paths(&[selected("B", SelectionOrigin::Manual)])?;
            assert_eq!(
                candidate.managed.0.output.pointer("/outbounds/0/default"),
                Some(&json!("B"))
            );
            *candidate
                .managed
                .0
                .output
                .pointer_mut("/outbounds/0/default")
                .ok_or(PathIssue::Graph)? = json!("DIRECT");
            assert_eq!(
                candidate.audit_paths(&[]).err(),
                Some(PathIssue::Group(0, ImpactCode::SelectionLost))
            );
            let missing = source.replace("default-selected: B", "default-selected: missing");
            assert!(bound(&missing).is_err());
            let lost = source.replace(
                "type: socks5, server: b.invalid",
                "type: unknown, server: b.invalid",
            );
            assert!(bound(&lost).is_err());
        }
        Ok(())
    }

    #[test]
    fn converted_naive_listener_is_not_an_audited_desktop_socket() -> Result<(), PathIssue> {
        let source = format!("{SOURCE}listeners: [{{name: extra, type: naive, listen: 127.0.0.1, port: 17891, users: [{{username: user, password: pass}}]}}]\n");
        let candidate = bound(&source)?;
        assert_eq!(
            candidate.managed.0.output.pointer("/inbounds/1/type"),
            Some(&json!("naive"))
        );
        assert_eq!(candidate.audit_listeners(), Err(ImpactCode::ProtectionLost));
        Ok(())
    }

    #[test]
    fn wildcard_and_mapped_listener_conflicts_include_the_controller() -> Result<(), PathIssue> {
        for address in ["0.0.0.0", "::", "::ffff:127.0.0.1", "127.0.0.2"] {
            for port in [17890, 19090, 17891] {
                let text = format!("{SOURCE}listeners: [{{type: http, listen: '{address}', name: extra, port: {port}}}]\n");
                let candidate = bound(&text)?;
                assert_eq!(
                    candidate.audit_listeners().is_ok(),
                    address == "127.0.0.2" || port == 17891,
                    "{address} {port}"
                );
            }
        }
        Ok(())
    }

    #[test]
    fn merged_bindings_require_exact_order_and_identical_complete_actions() -> Result<(), PathIssue>
    {
        let listeners = |first: &str, second: &str| {
            format!("{SOURCE}listeners: [{{name: one, type: http, listen: 127.0.0.1, port: 17001, proxy: {first}}}, {{name: two, type: http, listen: 127.0.0.1, port: 17002, proxy: {second}}}]\n")
        };
        for target in ["REJECT", "DIRECT", "G"] {
            let source = listeners(target, target);
            let checked = bound(&source)?
                .finish(&[])
                .map_err(|_issue| PathIssue::Graph)?;
            assert_eq!(checked.listeners().len(), 3);
            for wrong in [
                json!({"inbound":[], "action":"reject"}),
                json!({"inbound":["one"], "action":"reject"}),
                json!({"inbound":["one","one"], "action":"reject"}),
                json!({"inbound":["two","one"], "action":"reject"}),
                json!({"inbound":["one","two"], "action":"reject","network":["tcp"]}),
                json!({"inbound":["one","two"], "action":"reject","outbound":"DIRECT"}),
            ] {
                let mut candidate = bound(&source)?;
                *candidate
                    .managed
                    .0
                    .output
                    .pointer_mut("/route/rules/1")
                    .ok_or(PathIssue::Graph)? = wrong;
                assert_eq!(candidate.audit_listeners(), Err(ImpactCode::ProtectionLost));
            }
        }
        let mut mixed = bound(&listeners("REJECT", "DIRECT"))?;
        assert!(mixed.audit_listeners().is_ok());
        let rules = mixed
            .managed
            .0
            .output
            .pointer_mut("/route/rules")
            .and_then(Json::as_array_mut)
            .ok_or(PathIssue::Graph)?;
        rules.splice(
            1..3,
            [json!({"inbound":["one","two"], "outbound":"DIRECT"})],
        );
        assert_eq!(mixed.audit_listeners(), Err(ImpactCode::ProtectionLost));
        Ok(())
    }

    #[test]
    fn only_expected_sockets_users_and_pre_dns_bindings_are_accepted() -> Result<(), PathIssue> {
        let source = format!("{SOURCE}authentication: ['global:pass:with:colons']\nlisteners: [{{type: mixed, listen: '::1', name: probe, port: 7891, users: [{{username: local, password: token}}], proxy: G}}]\n");
        let listeners = bound(&source)?
            .audit_listeners()
            .map_err(|_issue| PathIssue::Graph)?;
        assert_eq!(listeners.len(), 2);
        for (path, value) in [
            ("/inbounds/0/users", json!([])),
            ("/inbounds/1/users/0/password", json!("changed")),
            ("/inbounds/0/listen", json!("::")),
            ("/inbounds/1/listen_port", json!(19090)),
            ("/route/rules/0", json!({"outbound":"DIRECT"})),
            ("/route/rules/1/outbound", json!("DIRECT")),
        ] {
            let mut candidate = bound(&source)?;
            *candidate
                .managed
                .0
                .output
                .pointer_mut(path)
                .ok_or(PathIssue::Graph)? = value;
            assert_eq!(candidate.audit_listeners(), Err(ImpactCode::ProtectionLost));
        }
        let mut extra = bound(&source)?;
        extra
            .managed
            .0
            .output
            .pointer_mut("/route/rules")
            .and_then(Json::as_array_mut)
            .ok_or(PathIssue::Graph)?
            .insert(1, json!({"outbound":"DIRECT"}));
        assert_eq!(extra.audit_listeners(), Err(ImpactCode::ProtectionLost));
        Ok(())
    }

    #[test]
    fn only_explicit_dns_inbounds_may_bypass_normal_policy() -> Result<(), PathIssue> {
        for sniffer in ["", "sniffer: {enable: false, override-destination: true}\n"] {
            for listen in ["", "listen: '127.0.0.1:1053', "] {
                let text = format!("{SOURCE}{sniffer}dns: {{{listen}enable: true, nameserver: ['127.0.0.1:1153']}}\n");
                for added in [
                    json!({"action":"sniff"}),
                    json!({"protocol":"dns", "action":"hijack-dns"}),
                    json!({"inbound":["mixed-in"], "action":"hijack-dns"}),
                ] {
                    let mut candidate = bound(&text)?;
                    assert!(candidate.audit_listeners().is_ok());
                    let rules = candidate
                        .managed
                        .0
                        .output
                        .pointer_mut("/route/rules")
                        .and_then(Json::as_array_mut)
                        .ok_or(PathIssue::Graph)?;
                    assert!(!rules.contains(&added));
                    rules.insert(1, added);
                    assert_eq!(candidate.audit_listeners(), Err(ImpactCode::ProtectionLost));
                    assert!(candidate.finish(&[]).is_err());
                }
            }
        }
        for spec in ["{enable: true}", "{enable: bad}", "true"] {
            assert!(bound(&format!("{SOURCE}sniffer: {spec}\n")).is_err());
        }
        Ok(())
    }

    #[test]
    fn tun_and_tcp_only_listener_protection_precede_dispatch() -> Result<(), PathIssue> {
        let source = format!("{SOURCE}interface-name: eth0\nrouting-mark: 77\ntun: {{enable: true, dns-hijack: ['any:53','tcp://any:53'], strict-route: true, stack: system, mtu: 1400, route-exclude-address: ['192.0.2.0/24']}}\nlisteners: [{{type: mixed, listen: '127.0.0.1', name: probe, port: 7891, udp: false, proxy: G}}]\n");
        let candidate = bound(&source)?;
        candidate
            .audit_listeners()
            .map_err(|_issue| PathIssue::Graph)?;
        candidate
            .audit_routes()
            .map_err(|_issue| PathIssue::Graph)?;
        assert_eq!(
            candidate.managed.0.output.pointer("/route/rules/0"),
            Some(&json!({"inbound":["tun-in"],"port":[53],"action":"hijack-dns"}))
        );
        assert_eq!(
            candidate.managed.0.output.pointer("/route/rules/1"),
            Some(&json!({"inbound":["probe"],"network":["udp"],"action":"reject","method":"drop"}))
        );
        for (path, value) in [
            ("/inbounds/1/strict_route", json!(false)),
            ("/inbounds/1/route_exclude_address", json!(["0.0.0.0/0"])),
            ("/route/auto_detect_interface", json!(false)),
            ("/route/default_interface", json!("lo")),
            ("/route/default_mark", json!(0)),
            ("/route/rules/0/port", json!([80])),
            ("/route/rules/1/network", json!(["tcp"])),
        ] {
            let mut changed = bound(&source)?;
            *changed
                .managed
                .0
                .output
                .pointer_mut(path)
                .ok_or(PathIssue::Graph)? = value;
            assert_eq!(changed.audit_listeners(), Err(ImpactCode::ProtectionLost));
        }
        assert!(bound(&source.replace("'tcp://any:53'", "'tcp://any:54'")).is_err());
        assert!(bound(&source.replace("stack: system", "stack: mixed")).is_err());
        Ok(())
    }

    #[test]
    fn no_resolver_list_can_silently_degrade_to_its_first_server() -> Result<(), PathIssue> {
        let config = SOURCE.replace("MATCH,G", "MATCH,DIRECT") + "dns:\n  enable: true\n  default-nameserver: ['127.0.0.1:1053']\n  nameserver: ['127.0.0.1:1153']\n  proxy-server-nameserver: ['127.0.0.1:1253']\n  nameserver-policy: {'foo.invalid': ['127.0.0.1:1353']}\n";
        for port in [1053, 1153, 1253, 1353] {
            let original = format!("'127.0.0.1:{port}'");
            let second = "'127.0.0.1:1453'";
            for single in [&original, second] {
                assert_eq!(
                    bound(&config.replace(&original, single))?.audit_dns(),
                    Ok(())
                );
            }
            for pair in [
                format!("{original},{second}"),
                format!("{second},{original}"),
            ] {
                assert_eq!(
                    bound(&config.replace(&original, &pair))?.finish(&[]).err(),
                    Some(crate::managed::AuditIssue::Dns(
                        ImpactCode::ResolverRedundancyLost
                    ))
                );
            }
        }
        Ok(())
    }

    #[test]
    fn only_proxy_hostnames_use_the_private_node_resolver() -> Result<(), PathIssue> {
        let config = SOURCE.replace("MATCH,G", "MATCH,DIRECT") + "dns:\n  enable: true\n  nameserver: ['127.0.0.1:1153']\n  proxy-server-nameserver: ['127.0.0.1:1253']\n  nameserver-policy: {'foo.invalid': '127.0.0.1:1353'}\n";
        for prior in [false, true] {
            for server in ["b.invalid", "127.0.0.1"] {
                let mut text = config.replace("b.invalid", server);
                if prior {
                    text = text.replace(
                        "'MATCH,DIRECT'",
                        "'IP-CIDR,192.0.2.0/24,REJECT','MATCH,DIRECT'",
                    );
                }
                let mut candidate = bound(&text)?;
                assert_eq!(candidate.audit_dns(), Ok(()));
                assert!(candidate.audit_routes().is_ok());
                assert!(candidate.audit_listeners().is_ok());
                let output = &mut candidate.managed.0.output;
                assert_eq!(
                    output.pointer("/route/default_domain_resolver"),
                    Some(&json!("dns-0"))
                );
                assert_eq!(
                    output
                        .pointer("/outbounds/3/domain_resolver")
                        .and_then(Json::as_str),
                    (server == "b.invalid").then_some("dns-1")
                );
                assert_eq!(
                    output.pointer("/route/rules/4"),
                    Some(
                        &json!({"domain":["localhost","localhost."],"invert":true,"action":"resolve"})
                    )
                );
                *output
                    .pointer_mut("/route/rules/4")
                    .ok_or(PathIssue::Graph)? = json!({"action":"sniff"});
                assert_eq!(candidate.audit_dns(), Err(ImpactCode::ProtectionLost));
            }
        }
        for path in [
            "/route/default_domain_resolver",
            "/outbounds/3/domain_resolver",
        ] {
            let mut candidate = bound(&config)?;
            *candidate
                .managed
                .0
                .output
                .pointer_mut(path)
                .ok_or(PathIssue::Graph)? = json!("dns-2");
            assert_eq!(candidate.audit_dns(), Err(ImpactCode::ProtectionLost));
        }
        assert_eq!(
            bound(&config.replace("MATCH,DIRECT", "MATCH,G"))?.audit_dns(),
            Err(ImpactCode::ProtectionLost)
        );
        assert_eq!(
            bound(&(config + "mode: global\n"))?.audit_dns(),
            Err(ImpactCode::ProtectionLost)
        );
        Ok(())
    }

    #[test]
    fn split_resolver_restricts_all_modes_and_requires_readback() -> Result<(), PathIssue> {
        let source = SOURCE.replace("MATCH,G", "MATCH,DIRECT") + "dns:\n  enable: true\n  nameserver: ['127.0.0.1:1153']\n  proxy-server-nameserver: ['127.0.0.1:1253']\n  nameserver-policy: {'+.policy.invalid': '127.0.0.1:1353'}\n";
        for initial in ["rule", "direct"] {
            let text = format!("{source}mode: {initial}\n");
            let checked = bound(&text)?
                .finish(&[])
                .map_err(|_issue| PathIssue::Graph)?;
            let modes = checked.modes();
            assert_eq!(modes.initial(), initial);
            assert!(modes.patch("global").is_err());
            assert!(modes.patch("direct").is_ok());
            let reply = json!({"mode":"rule","mode-list":["direct","rule"]});
            assert!(modes.confirmed("rule", &reply));
            assert!(!modes.confirmed("direct", &reply));
            assert!(!modes.confirmed(
                "rule",
                &json!({"mode":"rule","mode-list":["direct","global","rule"]})
            ));
            assert!(bound(&text.replace("MATCH,DIRECT", "MATCH,G"))?
                .finish(&[])
                .is_err());
        }
        let ordinary = bound(SOURCE)?
            .finish(&[])
            .map_err(|_issue| PathIssue::Graph)?;
        assert!(ordinary.modes().patch("global").is_ok());
        Ok(())
    }

    #[test]
    fn dns_server_detour_bootstrap_policy_and_fake_ip_are_not_interchangeable(
    ) -> Result<(), PathIssue> {
        let source = format!("{SOURCE}dns:\n  enable: true\n  use-hosts: false\n  ipv6: true\n  default-nameserver: ['[::1]:1053']\n  nameserver: ['https://resolver.test:8443/q#G']\n  proxy-server-nameserver: ['tcp://127.0.0.1:15353']\n  nameserver-policy: {{'+.local': 'tcp://127.0.0.1:15353'}}\n  enhanced-mode: fake-ip\n  fake-ip-filter: ['*.lan', '+.internal']\n");
        assert_eq!(bound(&source)?.audit_dns(), Err(ImpactCode::ProtectionLost));
        let proxy_only = source.replace("MATCH,G", "MATCH,B");
        assert_eq!(bound(SOURCE)?.audit_dns(), Ok(()));
        assert_eq!(bound(&proxy_only)?.audit_dns(), Ok(()));
        for (path, value) in [
            ("/dns/servers/0/server_port", json!(53)),
            ("/dns/servers/1/detour", json!("DIRECT")),
            ("/dns/servers/1/domain_resolver", json!("dns-local")),
            ("/dns/servers/1/path", json!("/other")),
            ("/dns/final", json!("dns-0")),
            ("/dns/rules/0/server", json!("dns-1")),
            ("/dns/rules/0/rules/1/domain_regex", json!([".*"])),
            ("/route/default_domain_resolver", json!("dns-2")),
        ] {
            let mut candidate = bound(&proxy_only)?;
            *candidate
                .managed
                .0
                .output
                .pointer_mut(path)
                .ok_or(PathIssue::Graph)? = value;
            assert_eq!(candidate.audit_dns(), Err(ImpactCode::ProtectionLost));
        }
        assert_eq!(
            bound(&proxy_only.replace("#G", "#missing"))?.audit_dns(),
            Err(ImpactCode::ProtectionLost)
        );
        Ok(())
    }

    #[test]
    fn enhanced_mode_is_shared_by_dns_routes_and_database_after_merge() -> Result<(), PathIssue> {
        use crate::singbox::render::{document, TranslationIssue};
        let source = |mode: &str| {
            format!("{SOURCE}ipv6: true\nbase: &base {{enhanced-mode: {mode}}}\ndns: {{<<: *base, enable: true, ipv6: true, listen: '127.0.0.1:1053', nameserver: ['127.0.0.1:1153']}}\n")
        };
        let audit = |mode: &str| {
            bound(&source(mode))?
                .finish(&[])
                .map_err(|_error| PathIssue::Graph)
        };
        for (mode, expected) in [("fake-ip", true), ("redir-host", false)] {
            let canonical = audit(mode)?;
            assert_eq!(canonical.fake_ip_database().is_some(), expected);
            for spelling in [
                mode.to_ascii_uppercase(),
                mode.replace('i', "I").replace('f', "F"),
            ] {
                assert!(audit(&spelling)?.bytes() == canonical.bytes());
                let before_ip = source(&spelling)
                    .replace("'MATCH,G'", "'IP-CIDR,192.0.2.0/24,REJECT','MATCH,G'");
                assert_eq!(bound(&before_ip)?.audit_routes().is_err(), expected);
            }
        }
        for malformed in ["[]", "true", "'fake-ip '", "'other'"] {
            assert_eq!(
                document(&source(malformed)).err(),
                Some(TranslationIssue::DnsEnhancedMode)
            );
        }
        Ok(())
    }

    #[test]
    fn fake_addresses_precede_real_policies_and_exceptions_keep_their_resolver(
    ) -> Result<(), PathIssue> {
        let text = SOURCE.replace("MATCH,G", "MATCH,DIRECT").replace("b.invalid","127.0.0.1") + "dns:\n  enable: true\n  use-hosts: false\n  ipv6: true\n  enhanced-mode: fake-ip\n  nameserver: ['127.0.0.1:1153']\n  nameserver-policy: {'foo.invalid': '127.0.0.1:1353'}\n";
        for (mode, invert) in [("blacklist", true), ("whitelist", false)] {
            let mut candidate = bound(&format!(
                "{text}  fake-ip-filter: ['foo.invalid']\n  fake-ip-filter-mode: {mode}\n"
            ))?;
            assert_eq!(candidate.audit_dns(), Ok(()));
            let rules = candidate
                .managed
                .0
                .output
                .pointer_mut("/dns/rules")
                .and_then(Json::as_array_mut)
                .ok_or(PathIssue::Graph)?;
            let first = rules.first().ok_or(PathIssue::Graph)?;
            assert_eq!(
                first.pointer("/rules/0/query_type"),
                Some(&json!(["A", "AAAA"]))
            );
            assert_eq!(
                first
                    .pointer("/rules/1/invert")
                    .and_then(Json::as_bool)
                    .unwrap_or(false),
                invert
            );
            assert_eq!(first.get("server"), Some(&json!("dns-fakeip")));
            let service = rules.get(1).ok_or(PathIssue::Graph)?;
            assert_eq!(service.pointer("/rules/1"), first.pointer("/rules/1"));
            assert_eq!(
                service.pointer("/rules/0/query_type"),
                Some(&json!([64, 65]))
            );
            assert_eq!(service.get("action"), Some(&json!("predefined")));
            assert_eq!(service.get("rcode"), Some(&json!("NOERROR")));
            assert_eq!(
                rules.get(2),
                Some(&json!({"domain":["foo.invalid"],"server":"dns-1"}))
            );
            rules.remove(1);
            assert_eq!(candidate.audit_dns(), Err(ImpactCode::ProtectionLost));
        }
        let default = bound(&text)?;
        assert_eq!(
            default.managed.0.output.pointer("/dns/rules/0"),
            Some(&json!({"server":"dns-fakeip","query_type":["A","AAAA"]}))
        );
        assert_eq!(
            default.managed.0.output.pointer("/dns/rules/1"),
            Some(&json!({"query_type":[64,65],"action":"predefined","rcode":"NOERROR"}))
        );
        Ok(())
    }

    #[test]
    fn configured_v6_pool_does_not_enable_synthetic_aaaa_or_disable_real_exceptions(
    ) -> Result<(), PathIssue> {
        let base = SOURCE
            .replace("MATCH,G", "MATCH,DIRECT")
            .replace("b.invalid", "127.0.0.1");
        for pool in [
            "",
            "  fake-ip-range6: '2001:db8::1/64'",
            "  fake-ip-range6: 'fd00::1/64'",
        ] {
            let text = format!("{base}ipv6: true\ndns:\n  enable: true\n  use-hosts: false\n  ipv6: true\n  enhanced-mode: fake-ip\n  nameserver: ['127.0.0.1:1153']\n  fake-ip-filter: ['real.invalid']\n{pool}\n");
            let mut candidate = bound(&text)?;
            assert_eq!(candidate.audit_dns(), Ok(()));
            let output = &mut candidate.managed.0.output;
            assert_eq!(
                output.pointer("/dns/rules/0/rules/0/query_type"),
                Some(&json!(["A", "AAAA"]))
            );
            assert_eq!(
                output.pointer("/dns/rules/0/rules/1/domain"),
                Some(&json!(["real.invalid"]))
            );
            assert_eq!(
                output.pointer("/dns/rules/0/rules/1/invert"),
                Some(&json!(true))
            );
            let fake = output
                .pointer_mut("/dns/servers")
                .and_then(Json::as_array_mut)
                .and_then(|list| {
                    list.iter_mut()
                        .find(|v| v.get("type") == Some(&json!("fakeip")))
                })
                .and_then(Json::as_object_mut)
                .ok_or(PathIssue::Graph)?;
            assert!(!fake.contains_key("inet6_range"));
            fake.insert("inet6_range".to_owned(), json!("fd00::1/64"));
            assert_eq!(candidate.audit_dns(), Err(ImpactCode::ProtectionLost));
        }
        Ok(())
    }

    #[test]
    fn upstream_addresses_have_their_own_hosts_and_bootstrap_policy() -> Result<(), PathIssue> {
        let base = SOURCE
            .replace("b.invalid", "127.0.0.1")
            .replace("MATCH,G", "MATCH,DIRECT");
        for name in ["localhost", "LOCALHOST", "localhost.", "normal.invalid"] {
            for policy in [false, true] {
                let settings = if policy {
                    format!("  nameserver: ['127.0.0.1:15354']\n  nameserver-policy: {{'query.invalid': '{name}:15355'}}")
                } else {
                    format!("  nameserver: ['{name}:15355']")
                };
                let text = format!("{base}ipv6: false\ndns:\n  enable: true\n  default-nameserver: ['127.0.0.1:15353']\n{settings}\n");
                let mut candidate = bound(&text)?;
                assert_eq!(candidate.audit_dns(), Ok(()), "{name} {policy}");
                let index = if policy { 2 } else { 1 };
                let actual = candidate
                    .managed
                    .0
                    .output
                    .pointer_mut(&format!("/dns/servers/{index}/domain_resolver"))
                    .ok_or(PathIssue::Graph)?;
                let local = name.eq_ignore_ascii_case("localhost");
                let resolver = if local { "local-hosts" } else { "dns-0" };
                assert_eq!(*actual, json!({"server":resolver,"strategy":"ipv4_only"}));
                *actual = json!({"server":"wrong","strategy":"ipv4_only"});
                assert_eq!(candidate.audit_dns(), Err(ImpactCode::ProtectionLost));
                if local {
                    let detour = text.replace(":15355'", ":15355#G'");
                    assert!(bound(&detour).is_err());
                }
            }
        }
        Ok(())
    }

    #[test]
    fn localhost_proxy_never_inherits_the_upstream_node_resolver() -> Result<(), PathIssue> {
        for extra in ["", "dns: {enable: true, nameserver: ['127.0.0.1:1153']}\n",
            "ipv6: false\ndns: {enable: true, nameserver: ['127.0.0.1:1153'], proxy-server-nameserver: ['127.0.0.1:1253']}\n"] {
            let text = format!("{SOURCE}{extra}").replace("b.invalid", "localhost");
            let mut candidate = bound(&text)?;
            assert_eq!(candidate.audit_dns(), Ok(()));
            let resolver = candidate.managed.0.output.pointer_mut("/outbounds/3/domain_resolver").ok_or(PathIssue::Graph)?;
            assert_eq!(*resolver, json!({"server":"local-hosts","strategy":"ipv4_only"}));
            *resolver = json!({"server":"dns-0","strategy":"ipv4_only"});
            assert_eq!(candidate.audit_dns(), Err(ImpactCode::ProtectionLost));
            for alias in ["LOCALHOST", "localhost.", "LocalHost."] {
                assert!(bound(&text.replace("localhost", alias)).is_err());
            }
        }
        Ok(())
    }

    #[test]
    fn local_dns_answers_precede_synthesis_and_are_audited_by_origin() -> Result<(), PathIssue> {
        for (hosts, local) in [
            ("", true),
            ("use-hosts: true, ", true),
            ("use-hosts: false, ", false),
        ] {
            let source = format!("{SOURCE}dns: {{{hosts}enable: true, ipv6: true, listen: '127.0.0.1:1053', nameserver: ['127.0.0.1:1153'], enhanced-mode: fake-ip}}");
            let mut candidate = bound(&source)?;
            assert_eq!(candidate.audit_dns(), Ok(()));
            let rules = candidate
                .managed
                .0
                .output
                .pointer_mut("/dns/rules")
                .and_then(Json::as_array_mut)
                .ok_or(PathIssue::Graph)?;
            let fake = rules
                .iter()
                .position(|v| v.get("server") == Some(&json!("dns-fakeip")));
            assert_eq!(fake, Some(if local { 2 } else { 0 }));
            if local {
                let a = rules.get(1).ok_or(PathIssue::Graph)?;
                assert_eq!(a.get("inbound"), Some(&json!(["dns-in"])));
                assert_eq!(a.get("server"), Some(&json!("local-hosts")));
                rules.reverse();
                assert_eq!(candidate.audit_dns(), Err(ImpactCode::ProtectionLost));
            }
        }
        Ok(())
    }

    #[test]
    fn incoming_aaaa_requires_both_dns_and_global_ipv6_on_either_listener_family(
    ) -> Result<(), PathIssue> {
        for address in ["127.0.0.1:1053", "[::1]:1053"] {
            for top in ["", "ipv6: true\n", "ipv6: false\n"] {
                for flag in ["", "ipv6: false, ", "ipv6: true, "] {
                    let base =
                        SOURCE.replace("'MATCH,G'", "'IP-CIDR,192.0.2.0/24,REJECT','MATCH,G'");
                    let config = format!("{base}{top}dns: {{{flag}enable: true, listen: '{address}', nameserver: ['127.0.0.1:15353'], proxy-server-nameserver: ['127.0.0.1:15354']}}\n");
                    let mut candidate = bound(&config)?;
                    assert_eq!(candidate.audit_dns(), Ok(()));
                    assert!(candidate.audit_routes().is_ok());
                    let output = &mut candidate.managed.0.output;
                    assert!(output.pointer("/dns/strategy").is_none());
                    let v4 = top == "ipv6: false\n";
                    for (path, tag) in [
                        ("/route/default_domain_resolver", "dns-0"),
                        ("/outbounds/3/domain_resolver", "dns-1"),
                    ] {
                        let expected = if v4 {
                            json!({"server":tag,"strategy":"ipv4_only"})
                        } else {
                            json!(tag)
                        };
                        assert_eq!(output.pointer(path), Some(&expected));
                    }
                    let action = output
                        .pointer_mut("/route/rules/4")
                        .ok_or(PathIssue::Graph)?;
                    assert_eq!(
                        action.get("strategy"),
                        v4.then(|| json!("ipv4_only")).as_ref()
                    );
                    *action = if v4 {
                        json!({"action":"resolve"})
                    } else {
                        json!({"action":"resolve","strategy":"ipv4_only"})
                    };
                    assert!(candidate.audit_routes().is_err());
                    let dns = candidate
                        .managed
                        .0
                        .output
                        .get_mut("dns")
                        .and_then(Json::as_object_mut)
                        .ok_or(PathIssue::Graph)?;
                    if !v4 && flag == "ipv6: true, " {
                        let local = dns.get("rules").ok_or(PathIssue::Graph)?;
                        assert_eq!(local.pointer("/0/domain/0"), Some(&json!("localhost")));
                        assert_eq!(local.pointer("/1/server"), Some(&json!("local-hosts")));
                        dns.insert("strategy".to_owned(), json!("ipv4_only"));
                    } else {
                        let guards = dns.remove("rules").ok_or(PathIssue::Graph)?;
                        assert_eq!(guards.pointer("/0/inbound"), Some(&json!(["dns-in"])));
                        assert_eq!(guards.pointer("/0/query_type"), Some(&json!(["AAAA"])));
                        assert_eq!(guards.pointer("/0/rcode"), Some(&json!("NOERROR")));
                    }
                    assert_eq!(candidate.audit_dns(), Err(ImpactCode::ProtectionLost));
                }
            }
        }
        Ok(())
    }

    #[test]
    fn local_dns_socket_requires_a_dedicated_rule_and_unoccupied_loopback() -> Result<(), PathIssue>
    {
        use crate::singbox::listeners::Protocol;
        let config = |listen: &str| {
            format!("{SOURCE}dns: {{enable: true, listen: '{listen}', nameserver: ['127.0.0.1:15353']}}\n")
        };
        for address in ["127.0.0.1:1053", "[::1]:1053"] {
            let mut candidate = bound(&config(address))?;
            assert_eq!(candidate.audit_dns(), Ok(()));
            let facts = candidate
                .audit_listeners()
                .map_err(|_issue| PathIssue::Graph)?;
            let dns = facts.last().ok_or(PathIssue::Graph)?;
            assert_eq!(dns.protocol, Protocol::Dns);
            assert_eq!(dns.address.to_string(), address);
            *candidate
                .managed
                .0
                .output
                .pointer_mut("/route/rules/0/action")
                .ok_or(PathIssue::Graph)? = json!("route");
            assert_eq!(candidate.audit_listeners(), Err(ImpactCode::ProtectionLost));
        }
        for invalid in ["0.0.0.0:1053", "[::]:1053", "127.0.0.1:0"] {
            assert!(bound(&config(invalid)).is_err());
        }
        for busy in ["127.0.0.1:19090", "127.0.0.1:17890"] {
            assert_eq!(
                bound(&config(busy))?.audit_listeners(),
                Err(ImpactCode::ProtectionLost)
            );
        }
        Ok(())
    }

    #[test]
    fn explicit_direct_is_safe_when_every_possible_exit_is_identical() -> Result<(), PathIssue> {
        for kind in ["fallback", "load-balance"] {
            let source = SOURCE
                .replace("type: select", &format!("type: {kind}"))
                .replace("A, DIRECT", "DIRECT");
            let nested = source.replace(
                "[DIRECT]}",
                "[D, DIRECT]}, {name: D, type: select, proxies: [DIRECT]}",
            );
            for text in [&source, &nested] {
                let config = bound(text)?
                    .finish(&[])
                    .map_err(|_issue| PathIssue::Graph)?;
                assert!(config
                    .report()
                    .diagnostics
                    .iter()
                    .any(|d| d.kind == crate::render::DiagKind::Approximated));
            }
            let mixed = nested.replace("proxies: [DIRECT]", "proxies: [A]");
            assert_eq!(
                bound(&mixed)?.audit_paths(&[]).err(),
                Some(PathIssue::Group(0, ImpactCode::ImplicitDirect))
            );
        }
        Ok(())
    }

    #[test]
    fn explicit_global_can_be_automatic_but_not_manually_restored() -> Result<(), PathIssue> {
        let source = SOURCE
            .replace(
                "type: select, name: G, proxies: [A, DIRECT]",
                "type: url-test, name: GLOBAL, proxies: [A]",
            )
            .replace("MATCH,G", "MATCH,GLOBAL");
        let choice = |origin| Selection {
            group: "GLOBAL",
            member: "A",
            origin,
        };
        bound(&source)?
            .finish(&[])
            .map_err(|_issue| PathIssue::Graph)?;
        let observed = bound(&source)?
            .finish(&recorded(&source, &[choice(SelectionOrigin::Automatic)])?)
            .map_err(|_issue| PathIssue::Graph)?;
        assert!(observed.paths().restore.is_empty());
        for origin in [SelectionOrigin::Remembered, SelectionOrigin::Manual] {
            assert_eq!(
                bound(&source)?.audit_paths(&[choice(origin)]).err(),
                Some(PathIssue::Selection(0, ImpactCode::SelectionLost))
            );
        }
        Ok(())
    }

    #[test]
    fn latency_races_must_not_promote_a_direct_backup() -> Result<(), PathIssue> {
        for kind in ["fallback", "load-balance"] {
            let source = SOURCE.replace("type: select", &format!("type: {kind}"));
            let nested = source.replace(
                "A, DIRECT]}",
                "A, D]}, {name: D, type: select, proxies: [B, DIRECT]}",
            );
            for text in [&source, &nested] {
                assert_eq!(
                    bound(text)?.audit_paths(&[]).err(),
                    Some(PathIssue::Group(0, ImpactCode::ImplicitDirect))
                );
            }
            let proxied = bound(&source.replace("A, DIRECT", "A, B"))?;
            proxied.audit_paths(&[])?;
            assert!(proxied
                .report()
                .diagnostics
                .iter()
                .any(|item| item.kind == crate::render::DiagKind::Approximated));
        }
        bound(&SOURCE.replace("type: select", "type: url-test"))?.audit_paths(&[])?;
        Ok(())
    }

    #[test]
    fn automatic_global_must_keep_default_order_and_known_targets() -> Result<(), PathIssue> {
        let global_mode = SOURCE.replace("MATCH,G", "MATCH,GLOBAL") + "mode: global\n";
        for (text, expected) in [
            (
                global_mode.clone(),
                json!(["DIRECT", "REJECT", "A", "B", "G"]),
            ),
            (
                global_mode.replace(
                    "proxy-groups: [{type: select, name: G, proxies: [A, DIRECT]}]",
                    "proxy-groups: []",
                ),
                json!(["DIRECT", "REJECT", "A", "B"]),
            ),
        ] {
            let rules = bound(&text)?;
            let global = rules
                .managed
                .0
                .output
                .get("outbounds")
                .and_then(Json::as_array)
                .and_then(|nodes| {
                    nodes
                        .iter()
                        .find(|v| v.get("tag").and_then(Json::as_str) == Some("GLOBAL"))
                })
                .ok_or(PathIssue::Graph)?;
            assert_eq!(global.get("outbounds"), Some(&expected));
            assert_eq!(global.get("default"), Some(&json!("DIRECT")));
            rules.audit_paths(&[])?;
            for member in ["REJECT", "A"] {
                assert_eq!(
                    rules
                        .audit_paths(&[Selection {
                            group: "GLOBAL",
                            member,
                            origin: SelectionOrigin::Remembered
                        }])?
                        .restore,
                    vec![0]
                );
            }
        }
        let mut weakened = bound(SOURCE)?;
        *weakened
            .managed
            .0
            .output
            .pointer_mut("/outbounds/5/type")
            .ok_or(PathIssue::Graph)? = json!("direct");
        assert_eq!(
            weakened.audit_paths(&[]).err(),
            Some(PathIssue::Global(ImpactCode::RejectionWeakened))
        );
        let mut changed = bound(SOURCE)?;
        let global = changed
            .managed
            .0
            .output
            .pointer_mut("/outbounds/1")
            .and_then(Json::as_object_mut)
            .ok_or(PathIssue::Graph)?;
        global.insert("default".to_owned(), json!("G"));
        assert_eq!(
            changed.audit_paths(&[]).err(),
            Some(PathIssue::Global(ImpactCode::SelectionLost))
        );
        let mut reordered = bound(SOURCE)?;
        *reordered
            .managed
            .0
            .output
            .pointer_mut("/outbounds/1/outbounds")
            .ok_or(PathIssue::Graph)? = json!(["DIRECT", "REJECT", "G", "A", "B"]);
        assert_eq!(
            reordered.audit_paths(&[]).err(),
            Some(PathIssue::Global(ImpactCode::GroupLosesExit))
        );
        let mut extra = bound(SOURCE)?;
        extra
            .managed
            .0
            .output
            .get_mut("outbounds")
            .and_then(Json::as_array_mut)
            .ok_or(PathIssue::Graph)?
            .push(json!({"tag":"extra","type":"direct"}));
        assert_eq!(extra.audit_paths(&[]).err(), Some(PathIssue::Graph));
        bound(
            &SOURCE
                .replace("name: G,", "name: GLOBAL,")
                .replace("MATCH,G", "MATCH,GLOBAL"),
        )?
        .audit_paths(&[])?;
        Ok(())
    }

    #[test]
    fn lost_proxy_cannot_turn_into_a_group_with_implicit_direct() -> Result<(), PathIssue> {
        let lost = SOURCE.replace(
            "type: socks5, server: a.invalid",
            "type: unknown, server: a.invalid",
        );
        for source in [lost.clone(), lost.replace("A, DIRECT", "A")] {
            assert_eq!(
                bound(&source)?.audit_paths(&[]).err(),
                Some(PathIssue::Group(0, ImpactCode::ImplicitDirect))
            );
        }
        Ok(())
    }

    #[test]
    fn changed_chain_default_or_endpoint_is_not_a_valid_substitute() -> Result<(), PathIssue> {
        for (path, value, expected) in [
            (
                "/outbounds/2/detour",
                json!("DIRECT"),
                PathIssue::Proxy(0, ImpactCode::DialerLost),
            ),
            ("/outbounds/2/detour", json!("G"), PathIssue::Graph),
            (
                "/outbounds/3/server",
                json!("a.invalid"),
                PathIssue::Proxy(1, ImpactCode::PathUnknown),
            ),
            (
                "/outbounds/0/default",
                json!("DIRECT"),
                PathIssue::Group(0, ImpactCode::SelectionLost),
            ),
        ] {
            let mut candidate = bound(SOURCE)?;
            *candidate
                .managed
                .0
                .output
                .pointer_mut(path)
                .ok_or(PathIssue::Graph)? = value;
            assert_eq!(candidate.audit_paths(&[]).err(), Some(expected));
        }
        Ok(())
    }

    #[test]
    fn controller_mode_does_not_replace_the_rule_mode_terminal_policy() -> Result<(), PathIssue> {
        for mode in ["rule", "global", "direct"] {
            for target in ["G", "DIRECT", "REJECT", "REJECT-DROP"] {
                let source = format!(
                    "mode: {mode}\n{}",
                    SOURCE.replace("MATCH,G", &format!("MATCH,{target}"))
                );
                let mut candidate = bound(&source)?;
                assert_eq!(
                    candidate
                        .managed
                        .0
                        .output
                        .pointer("/experimental/clash_api/default_mode"),
                    Some(&json!(mode))
                );
                assert_eq!(candidate.audit_fallback(), Ok(()));
                assert!(candidate.audit_routes().is_ok());
                assert!(candidate.audit_listeners().is_ok());
                if mode != "rule" {
                    let guard = candidate
                        .managed
                        .0
                        .output
                        .pointer_mut("/route/rules/3")
                        .ok_or(PathIssue::Graph)?;
                    assert_eq!(
                        guard,
                        &json!({"clash_mode":"rule","action":"reject","invert":true})
                    );
                    *guard = json!({"clash_mode":"rule","outbound":"DIRECT"});
                    assert_eq!(candidate.audit_fallback(), Err(ImpactCode::ProtectionLost));
                }
            }
        }
        for path in ["/route/rules/1/outbound", "/route/rules/2/clash_mode"] {
            let mut candidate = bound(SOURCE)?;
            *candidate
                .managed
                .0
                .output
                .pointer_mut(path)
                .ok_or(PathIssue::Graph)? = json!("changed");
            assert_eq!(candidate.audit_fallback(), Err(ImpactCode::ProtectionLost));
        }
        Ok(())
    }

    #[test]
    fn test_interval_must_fit_the_final_idle_timeout() -> Result<(), PathIssue> {
        for seconds in [300, 1799, 1800, 1801, 3600] {
            let text = SOURCE.replace(
                "type: select",
                &format!("type: url-test, interval: {seconds}"),
            );
            let mut rules = bound(&text)?;
            rules.audit_paths(&[])?;
            let group = rules
                .managed
                .0
                .output
                .get_mut("outbounds")
                .and_then(Json::as_array_mut)
                .and_then(|items| {
                    items
                        .iter_mut()
                        .find(|item| item.get("tag") == Some(&json!("G")))
                })
                .and_then(Json::as_object_mut)
                .ok_or(PathIssue::Graph)?;
            assert_eq!(group.get("interval"), Some(&json!(format!("{seconds}s"))));
            if seconds > 1800 {
                assert_eq!(
                    group.remove("idle_timeout"),
                    Some(json!(format!("{seconds}s")))
                );
            } else {
                assert!(group
                    .insert("idle_timeout".to_owned(), json!("1s"))
                    .is_none());
            }
            assert!(matches!(
                rules.audit_paths(&[]),
                Err(PathIssue::Group(0, _))
            ));
        }
        Ok(())
    }

    #[test]
    fn inbound_names_are_resolved_from_the_source_not_generated_tags() -> Result<(), PathIssue> {
        let top = SOURCE.replace("'MATCH,G'", "'IN-NAME,DEFAULT-MIXED,REJECT','MATCH,DIRECT'");
        let mut candidate = bound(&top)?;
        assert!(candidate.audit_routes().is_ok());
        let field = candidate
            .managed
            .0
            .output
            .pointer_mut("/route/rules/3/inbound")
            .ok_or(PathIssue::Graph)?;
        assert_eq!(*field, json!(["mixed-in"]));
        *field = json!(["DEFAULT-MIXED"]);
        assert_eq!(candidate.audit_routes().err().map(|e| e.source), Some(0));
        let reversed = SOURCE.replace("'MATCH,G'", "'IN-NAME,mixed-in,DIRECT','MATCH,REJECT'");
        let custom = reversed.replace(
            "mixed-port: 17890",
            "listeners: [{name: mixed-in, type: mixed, listen: 127.0.0.1, port: 17890}]",
        );
        assert!(bound(&custom)?.finish(&[]).is_ok());
        let collision =
            format!("{top}listeners: [{{name: DEFAULT-MIXED, type: mixed, port: 17990}}]\n");
        for invalid in [
            &reversed,
            &collision,
            &top.replace("DEFAULT-MIXED", "unknown"),
        ] {
            assert_eq!(
                bound(invalid)?.audit_routes().err().map(|e| e.source),
                Some(0)
            );
        }
        Ok(())
    }

    #[test]
    fn route_names_cover_rooted_requests_and_preserve_regex_escapes() -> Result<(), PathIssue> {
        let config = |operand: &str| {
            SOURCE.replace("'MATCH,G'", &format!("'{operand},REJECT','MATCH,DIRECT'"))
        };
        for (line, field, expected) in [
            (
                "DOMAIN,FoO.invalid",
                "domain",
                json!(["foo.invalid", "foo.invalid."]),
            ),
            (
                "DOMAIN-SUFFIX,FoO.invalid",
                "domain_suffix",
                json!(["foo.invalid", "foo.invalid."]),
            ),
            ("DOMAIN-KEYWORD,FoO", "domain_keyword", json!(["foo"])),
            (
                r"DOMAIN-REGEX,^FoO\.invalid$",
                "domain_regex",
                json!([r"(?i)^FoO\.invalid[.]?$"]),
            ),
            (
                "DOMAIN-REGEX,(?i)^FoO[.]invalid$",
                "domain_regex",
                json!(["(?i)^FoO[.]invalid[.]?$"]),
            ),
        ] {
            let mut candidate = bound(&config(line))?;
            assert!(candidate.audit_routes().is_ok(), "{line}");
            let values = candidate
                .managed
                .0
                .output
                .pointer_mut(&format!("/route/rules/3/{field}"))
                .ok_or(PathIssue::Graph)?;
            assert_eq!(*values, expected);
            *values = json!(["FoO.invalid"]);
            assert_eq!(
                candidate.audit_routes().err().map(|issue| issue.code),
                Some(ImpactCode::RejectionWeakened)
            );
        }
        for bad in [
            "DOMAIN,foo.invalid.",
            "DOMAIN-SUFFIX,invalid.",
            "DOMAIN-REGEX,(?-i)^Foo$",
            r"DOMAIN-REGEX,^foo\D$",
            "DOMAIN-REGEX,^a|b$",
        ] {
            assert!(bound(&config(bad))?.audit_routes().is_err(), "{bad}");
        }
        Ok(())
    }

    #[test]
    fn regex_operands_keep_internal_commas_and_target_boundaries() -> Result<(), PathIssue> {
        use crate::singbox::routes::RouteSpan;
        for kind in ["DOMAIN-REGEX", "PROCESS-PATH-REGEX"] {
            for pattern in ["^ab{1,2}.test$", "^[ab,cd]+$", "^simple$"] {
                for suffix in ["", ",no-resolve"] {
                    let text = SOURCE.replace(
                        "'MATCH,G'",
                        &format!("'{kind},{pattern},REJECT{suffix}','MATCH,DIRECT'"),
                    );
                    assert_eq!(
                        bound(&text)?.audit_routes(),
                        Ok(vec![RouteSpan {
                            source: 0..1,
                            target: 3
                        }])
                    );
                }
            }
            for suffix in ["unknown-flag", "DIRECT", "no-resolve,no-resolve"] {
                let text = SOURCE.replace(
                    "'MATCH,G'",
                    &format!("'{kind},^ab{{1,2}}$,REJECT,{suffix}','MATCH,DIRECT'"),
                );
                assert!(bound(&text)?.audit_routes().is_err());
            }
        }
        Ok(())
    }

    #[test]
    fn ordered_routes_retain_source_ranges_and_fail_closed_on_policy_changes(
    ) -> Result<(), PathIssue> {
        use crate::singbox::routes::{RouteIssue, RouteSpan};
        let source = SOURCE.replace("'MATCH,G'", "'DOMAIN,a.test,REJECT','DOMAIN-SUFFIX,b.test,REJECT','DOMAIN,a.test,REJECT','DOMAIN,c.test,G','IP-CIDR,192.0.2.0/24,G','NETWORK,UDP,REJECT-DROP','MATCH,DIRECT'");
        let routes = bound(&source)?
            .audit_routes()
            .map_err(|_issue| PathIssue::Graph)?;
        assert_eq!(
            routes,
            vec![
                RouteSpan {
                    source: 0..3,
                    target: 3
                },
                RouteSpan {
                    source: 3..4,
                    target: 4
                },
                RouteSpan {
                    source: 4..5,
                    target: 6
                },
                RouteSpan {
                    source: 5..6,
                    target: 7
                }
            ]
        );
        for (path, value, index, code) in [
            (
                "/route/rules/3/domain_suffix",
                json!(["elsewhere.test"]),
                0,
                ImpactCode::RejectionWeakened,
            ),
            (
                "/route/rules/4/outbound",
                json!("DIRECT"),
                3,
                ImpactCode::ImplicitDirect,
            ),
            (
                "/route/rules/5/action",
                json!("sniff"),
                4,
                ImpactCode::ProtectionLost,
            ),
            (
                "/route/rules/7/method",
                json!("default"),
                5,
                ImpactCode::RejectionWeakened,
            ),
        ] {
            let mut candidate = bound(&source)?;
            *candidate
                .managed
                .0
                .output
                .pointer_mut(path)
                .ok_or(PathIssue::Graph)? = value;
            assert_eq!(
                candidate.audit_routes().err(),
                Some(RouteIssue {
                    source: index,
                    code
                })
            );
        }
        for rule in ["IP-ASN,100,G", "DOMAIN,lost.test,missing", "MATCH,DIRECT"] {
            let candidate = bound(&SOURCE.replace("'MATCH,G'", &format!("'{rule}','MATCH,G'")))?;
            assert!(candidate.audit_routes().is_err());
        }
        Ok(())
    }

    #[test]
    fn no_resolve_only_supplies_the_known_local_address() -> Result<(), PathIssue> {
        let source = SOURCE.replace(
            "'MATCH,G'",
            "'IP-CIDR,127.0.0.0/8,REJECT,no-resolve','MATCH,DIRECT'",
        );
        for extra in ["", "dns: {enable: true, nameserver: ['127.0.0.1:15353']}\n"] {
            let text = format!("{source}{extra}");
            let mut candidate = bound(&text)?;
            assert!(candidate.audit_routes().is_ok());
            assert!(candidate.audit_dns().is_ok());
            *candidate
                .managed
                .0
                .output
                .pointer_mut("/route/rules/0/domain/0")
                .ok_or(PathIssue::Graph)? = json!("sample.invalid");
            assert!(candidate.audit_listeners().is_err());
            let server = candidate
                .managed
                .0
                .output
                .pointer_mut("/dns/servers")
                .and_then(Json::as_array_mut)
                .and_then(|v| v.last_mut())
                .ok_or(PathIssue::Graph)?;
            *server
                .pointer_mut("/predefined/localhost")
                .ok_or(PathIssue::Graph)? = json!("192.0.2.1");
            assert!(candidate.audit_dns().is_err());
        }
        Ok(())
    }

    #[test]
    fn protection_requires_both_udp_filters_and_exact_port_order() -> Result<(), PathIssue> {
        let source = SOURCE.replace("'MATCH,G'", "'AND,((NETWORK,UDP),(DST-PORT,3478)),G','AND,((DST-PORT,19302),(NETWORK,UDP)),G','DST-PORT,53,REJECT','DST-PORT,853,REJECT','GEOIP,LAN,DIRECT,no-resolve','MATCH,G'");
        let mut candidate = bound(&source)?;
        let spans = candidate
            .audit_routes()
            .map_err(|_issue| PathIssue::Graph)?;
        assert_eq!(spans.len(), 4);
        *candidate
            .managed
            .0
            .output
            .pointer_mut("/route/rules/4/rules/0/port/0")
            .ok_or(PathIssue::Graph)? = json!(80);
        assert_eq!(
            candidate.audit_routes().err().map(|issue| issue.source),
            Some(1)
        );
        Ok(())
    }

    #[test]
    fn terminal_route_must_preserve_explicit_direct_and_reject_actions() -> Result<(), PathIssue> {
        for target in ["DIRECT", "G", "REJECT", "REJECT-DROP"] {
            let mut rules = bound(&SOURCE.replace("MATCH,G", &format!("MATCH,{target}")))?;
            assert_eq!(rules.audit_fallback(), Ok(()));
            if target.starts_with("REJECT") {
                let last = rules
                    .managed
                    .0
                    .output
                    .pointer_mut("/route/rules")
                    .and_then(Json::as_array_mut)
                    .and_then(|items| items.last_mut())
                    .ok_or(PathIssue::Graph)?;
                *last = json!({"action":"reject","network":"tcp"});
                assert_eq!(rules.audit_fallback(), Err(ImpactCode::RejectionWeakened));
            } else if target == "G" {
                *rules
                    .managed
                    .0
                    .output
                    .pointer_mut("/route/final")
                    .ok_or(PathIssue::Graph)? = json!("DIRECT");
                assert_eq!(rules.audit_fallback(), Err(ImpactCode::ImplicitDirect));
            }
        }
        Ok(())
    }
}
