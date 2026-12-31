//! Compare resolver endpoints, bootstrap, DNS policy order and fake-IP
//! selection independently of the converter's diagnostics.
use super::rules::BoundRules;
use crate::ImpactCode;
use serde_json::{json, Value as Json};
use serde_yaml::Value as Yaml;
use std::{
    collections::{BTreeMap, BTreeSet},
    net::{IpAddr, SocketAddr},
};

const LOST: ImpactCode = ImpactCode::ProtectionLost;

// Every managed controller can switch to Direct. Supply this host
// before listener, mode or user policy, without consulting
// any upstream. A second resolve would overwrite the local result.
const LOCAL: [&str; 2] = ["localhost", "localhost."];

fn local_server() -> Json {
    json!({"type":"hosts","tag":"local-hosts","predefined":{"localhost":"127.0.0.1"}})
}

pub(super) fn local_rule() -> Json {
    json!({"domain":LOCAL,"action":"resolve","server":"local-hosts"})
}

pub(super) fn supply_local_address(source: &Yaml, output: &mut Json) -> Result<(), ImpactCode> {
    if source.get("hosts").is_some() {
        return Err(LOST);
    }
    bind_local_nodes(source, output)?;
    output
        .pointer_mut("/dns/servers")
        .and_then(Json::as_array_mut)
        .ok_or(LOST)?
        .push(local_server());
    Ok(())
}

pub(super) fn listener(source: &Yaml) -> Result<Option<SocketAddr>, ImpactCode> {
    let Some(value) = source
        .get("dns")
        .filter(|node| node.get("enable").and_then(Yaml::as_bool) == Some(true))
        .and_then(|node| node.get("listen"))
    else {
        return Ok(None);
    };
    value
        .as_str()
        .and_then(|s| s.parse::<SocketAddr>().ok())
        .filter(|s| s.ip().is_loopback() && s.port() != 0)
        .map(Some)
        .ok_or(LOST)
}

fn strings(input: Option<&Yaml>) -> Result<Vec<&str>, ImpactCode> {
    match input {
        None => Ok(Vec::new()),
        Some(Yaml::String(s)) => Ok(vec![s]),
        Some(list) => list
            .as_sequence()
            .ok_or(LOST)?
            .iter()
            .map(|v| v.as_str().ok_or(LOST))
            .collect(),
    }
}

// A sing-box route points at just one server. Declaring other servers in
// the registry does not make them participate when the first one fails.
fn single_resolver(input: Option<&Yaml>) -> Result<Option<&str>, ImpactCode> {
    match strings(input)?.as_slice() {
        [] => Ok(None),
        [only] => Ok(Some(*only)),
        _ => Err(ImpactCode::ResolverRedundancyLost),
    }
}

struct Servers<'a> {
    tags: BTreeMap<&'a str, String>,
    targets: BTreeSet<&'a str>,
    expected: Vec<Json>,
    bootstrap: Option<String>,
    source: &'a Yaml,
}

impl<'a> Servers<'a> {
    fn server(&mut self, raw: &'a str) -> Result<String, ImpactCode> {
        if let Some(tag) = self.tags.get(raw) {
            return Ok(tag.clone());
        }
        let tag = format!("dns-{}", self.tags.len());
        let (address, proxy) = raw
            .split_once('#')
            .map_or((raw, None), |(url, target)| (url, Some(target)));
        let (scheme, rest) = address.split_once("://").unwrap_or(("udp", address));
        let mut expected = match scheme {
            "system" | "local" if rest.is_empty() => json!({"type":"local","tag":tag}),
            "udp" | "tcp" | "tls" | "quic" | "https" | "h3" => {
                let default = match scheme {
                    "tls" | "quic" => 853,
                    "h3" | "https" => 443,
                    _ => 53,
                };
                let (authority, path) = rest
                    .split_once('/')
                    .map_or((rest, None), |(hp, p)| (hp, Some(p)));
                let (host, port) = host_port(authority, default)?;
                let mut item = json!({"tag":tag,"type":scheme,"server":host});
                let fields = item.as_object_mut().ok_or(LOST)?;
                if port != default {
                    fields.insert("server_port".to_owned(), json!(port));
                }
                match (scheme, path) {
                    (_, None) | ("https" | "h3", Some("dns-query")) => {}
                    ("https" | "h3", Some(value)) => {
                        fields.insert("path".to_owned(), json!(format!("/{value}")));
                    }
                    (_, Some("")) => {}
                    _ => return Err(LOST),
                }
                if local_upstream(host, proxy.is_some_and(|target| target != "DIRECT"))? {
                    fields.insert("domain_resolver".to_owned(), local_dial());
                } else if host.parse::<IpAddr>().is_err() {
                    fields.insert(
                        "domain_resolver".to_owned(),
                        dial(self.source, self.bootstrap.as_ref().ok_or(LOST)?),
                    );
                }
                item
            }
            _ => return Err(LOST),
        };
        if let Some(target) = proxy.filter(|s| *s != "DIRECT") {
            if !self.targets.contains(target) || target.contains(['&', '=']) {
                return Err(LOST);
            }
            expected
                .as_object_mut()
                .ok_or(LOST)?
                .insert("detour".to_owned(), json!(target));
        }
        self.tags.insert(raw, tag.clone());
        self.expected.push(expected);
        Ok(tag)
    }
}

fn host_port(authority: &str, default: u16) -> Result<(&str, u16), ImpactCode> {
    let parse = |s: &str| s.parse::<u16>().ok().filter(|p| *p != 0).ok_or(LOST);
    if let Some(v) = authority.strip_prefix('[') {
        let (addr, suffix) = v.split_once(']').ok_or(LOST)?;
        if addr.parse::<std::net::Ipv6Addr>().is_err() {
            return Err(LOST);
        }
        return Ok((
            addr,
            if suffix.is_empty() {
                default
            } else {
                parse(suffix.strip_prefix(':').ok_or(LOST)?)?
            },
        ));
    }
    if authority.parse::<IpAddr>().is_ok() {
        return Ok((authority, default));
    }
    let (host, port) = match authority.split_once(':') {
        Some((addr, p)) => (addr, parse(p)?),
        None => (authority, default),
    };
    if host.is_empty()
        || !host
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"-._".contains(&c))
    {
        return Err(LOST);
    }
    Ok((host, port))
}

// A leading dot and +. register subtrees. A wildcard inside that
// subtree cannot be represented by a literal domain_suffix, even if
// this is the only policy in its group.
fn check_pattern(pattern: &str) -> Result<(), ImpactCode> {
    if (pattern.starts_with('.') || pattern.starts_with("+.")) && pattern.contains('*') {
        return Err(LOST);
    }
    Ok(())
}

fn matchers(patterns: &[&str], target: &str) -> Result<Json, ImpactCode> {
    let mut fields = BTreeMap::<&str, Vec<String>>::new();
    for &pattern in patterns {
        check_pattern(pattern)?;
        let (key, value) = if let Some(category) = pattern.strip_prefix("geosite:") {
            (
                "rule_set",
                format!("geosite-{}", category.to_ascii_lowercase()),
            )
        } else if let Some(tag) = pattern.strip_prefix("rule-set:") {
            ("rule_set", tag.to_owned())
        } else if let Some(domain) = pattern.strip_prefix("+.") {
            ("domain_suffix", domain.to_owned())
        } else if pattern.starts_with('.') {
            ("domain_suffix", pattern.to_owned())
        } else if pattern.contains('*') {
            let mut parts = Vec::new();
            for label in pattern.split('.') {
                if label == "*" {
                    parts.push("[^.]+");
                } else if label
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"-_".contains(&c))
                {
                    parts.push(label);
                } else {
                    return Err(LOST);
                }
            }
            ("domain_regex", format!("^{}$", parts.join(r"\.")))
        } else {
            ("domain", pattern.to_owned())
        };
        if value.is_empty() {
            return Err(LOST);
        }
        // The source trie folds ordinary domain labels, including literal
        // labels of a wildcard. Provider tags remain case sensitive.
        let normalized = if key == "rule_set" {
            value
        } else {
            value.to_ascii_lowercase()
        };
        fields.entry(key).or_default().push(normalized);
    }
    let mut rule = json!(fields);
    rule.as_object_mut()
        .ok_or(LOST)?
        .insert("server".to_owned(), json!(target));
    Ok(rule)
}

// In Mihomo the leading category applies to the whole comma-separated
// list. submorph parses a prefix on each token instead. Keep provider names
// case sensitive and reject ambiguous combinations before fetching assets.
pub(super) fn policy_members(pattern: &str) -> Result<Vec<String>, ImpactCode> {
    let (prefix, body) = match pattern.trim().split_once(':') {
        Some((kind @ ("rule-set" | "geosite"), body)) => (kind, body),
        Some(_) => return Err(LOST),
        None => ("", pattern),
    };
    let mut seen = BTreeSet::new();
    let mut members = Vec::new();
    for term in body.split(',').map(str::trim) {
        if term.is_empty() || term.contains(':') {
            return Err(LOST);
        }
        let member = match prefix {
            "geosite" => format!("geosite:{}", term.to_ascii_lowercase()),
            "rule-set" => format!("rule-set:{term}"),
            _ => {
                check_pattern(term)?;
                term.to_ascii_lowercase()
            }
        };
        if !seen.insert(member.clone()) {
            return Err(LOST);
        }
        members.push(member);
    }
    Ok(members)
}

// The source answers SVCB and HTTPS locally on precisely the same domains
// as fake addresses. Exceptions and other record types must still reach
// their own policy resolver. Keep the shared predicate ahead of that table.
fn synthesis(dns: &Yaml) -> Result<Option<[Json; 2]>, ImpactCode> {
    let only = match dns.get("fake-ip-filter-mode").map(Yaml::as_str) {
        Some(Some("whitelist")) => true,
        Some(Some("blacklist")) | None => false,
        _ => return Err(LOST),
    };
    let filters = strings(dns.get("fake-ip-filter"))?;
    let mut addresses = json!({"query_type":["A","AAAA"]});
    let mut services = json!({"query_type":[64,65]});
    if filters.is_empty() {
        if only {
            return Ok(None);
        }
    } else {
        let mut condition = matchers(&filters, "dns-fakeip")?;
        let fields = condition.as_object_mut().ok_or(LOST)?;
        fields.remove("server");
        if !only {
            fields.insert("invert".to_owned(), json!(true));
        }
        let scoped = |query| json!({"type":"logical","mode":"and","rules":[query,condition]});
        addresses = scoped(addresses);
        services = scoped(services);
    }
    addresses
        .as_object_mut()
        .ok_or(LOST)?
        .insert("server".to_owned(), json!("dns-fakeip"));
    let action = services.as_object_mut().ok_or(LOST)?;
    action.insert("action".to_owned(), json!("predefined"));
    action.insert("rcode".to_owned(), json!("NOERROR"));
    Ok(Some([addresses, services]))
}

fn policy_root(rule: &Json) -> Option<&str> {
    rule.pointer("/domain/0")
        .or_else(|| rule.pointer("/domain_suffix/0"))?
        .as_str()
        .map(|name| name.trim_start_matches('.'))
}

// A contiguous group of ordinary domains is a longest-match lookup in
// Mihomo. A provider starts a new group and must never be crossed by a sort.
fn order_domains(rules: &mut [Json]) -> Result<(), ImpactCode> {
    for group in rules.split_mut(|r| r.get("rule_set").is_some()) {
        if group.len() <= 1 {
            continue;
        }
        // A later registration replaces the same trie key. In particular
        // +.example registers both the root and its descendants. Trying the
        // last entry first handles either overwrite order, and .example
        // still matches only subdomains. Keep unrelated siblings stable.
        let mut first = BTreeMap::new();
        for (index, rule) in group.iter().enumerate() {
            let name = policy_root(rule).ok_or(LOST)?;
            if name.is_empty() || name.contains('*') {
                return Err(LOST);
            }
            first.entry(name.to_owned()).or_insert(index);
        }
        group.reverse();
        group.sort_by_cached_key(|rule| {
            let name = policy_root(rule).unwrap_or_default();
            (
                std::cmp::Reverse(name.split('.').count()),
                first.get(name).copied(),
            )
        });
    }
    Ok(())
}

fn prioritize(dns: &Yaml, output: &mut Json) -> Result<(), ImpactCode> {
    let first = if dns.get("enhanced-mode").and_then(Yaml::as_str) == Some("fake-ip") {
        synthesis(dns)?
    } else {
        None
    };
    // Keep the converter's server assignments and check them independently
    // against the original policy after the final rule-set binding.
    let mut count = 0usize;
    if let Some(policies) = dns.get("nameserver-policy") {
        for pattern in policies.as_mapping().ok_or(LOST)?.keys() {
            count = count
                .checked_add(policy_members(pattern.as_str().ok_or(LOST)?)?.len())
                .ok_or(LOST)?;
        }
    }
    if count == 0 && first.is_none() {
        return Ok(());
    }
    let rules = output
        .pointer_mut("/dns/rules")
        .and_then(Json::as_array_mut)
        .ok_or(LOST)?;
    order_domains(rules.get_mut(..count).ok_or(LOST)?)?;
    let Some(synthetic) = first else {
        return Ok(());
    };
    if rules.len() <= count
        || rules
            .last()
            .and_then(|v| v.get("server"))
            .and_then(Json::as_str)
            != Some("dns-fakeip")
    {
        return Err(LOST);
    }
    rules.truncate(count);
    rules.splice(..0, synthetic);
    Ok(())
}

fn pool_range(dns: &Yaml) -> Result<&str, ImpactCode> {
    dns.get("fake-ip-range")
        .map_or(Ok("198.18.0.1/16"), |v| v.as_str().ok_or(LOST))
}

/// The pinned target receives only an IPv4 pool. Include the actual starting
/// address (even its host bits) and prefix length, independent of spelling.
pub(super) fn pool(source: &Yaml) -> Result<Option<[u8; 5]>, ImpactCode> {
    let Some(dns) = source.get("dns").filter(|dns| {
        dns.get("enable").and_then(Yaml::as_bool) == Some(true)
            && dns.get("enhanced-mode").and_then(Yaml::as_str) == Some("fake-ip")
    }) else {
        return Ok(None);
    };
    let (address, prefix) = pool_range(dns)?.split_once('/').ok_or(LOST)?;
    let [a, b, c, d] = address
        .parse::<std::net::Ipv4Addr>()
        .map_err(|_address| LOST)?
        .octets();
    let bits = prefix.parse::<u8>().ok().filter(|n| *n <= 32).ok_or(LOST)?;
    Ok(Some([a, b, c, d, bits]))
}

fn policies<'a>(servers: &mut Servers<'a>, dns: &'a Yaml) -> Result<Vec<Json>, ImpactCode> {
    let mut rules = Vec::new();
    if let Some(items) = dns.get("nameserver-policy") {
        for (pattern, values) in items.as_mapping().ok_or(LOST)? {
            let target = servers.server(single_resolver(Some(values))?.ok_or(LOST)?)?;
            for item in policy_members(pattern.as_str().ok_or(LOST)?)? {
                rules.push(matchers(&[&item], &target)?);
            }
        }
    }
    order_domains(&mut rules)?;
    if servers.bootstrap.is_none() {
        servers
            .expected
            .push(json!({"type":"local","tag":"dns-local"}));
    }
    if dns.get("enhanced-mode").and_then(Yaml::as_str) == Some("fake-ip") {
        if let Some(synthetic) = synthesis(dns)? {
            rules.splice(..0, synthetic);
        }
        let range = pool_range(dns)?;
        // The synthetic branch still accepts both query types. Without an
        // IPv6 pool, sing-box returns an empty AAAA without a real lookup.
        let fake = json!({"type":"fakeip","tag":"dns-fakeip","inet4_range":range});
        servers.expected.push(fake);
    }
    Ok(rules)
}

pub(super) fn split_policy(source: &Yaml) -> bool {
    source.get("dns").is_some_and(|dns| {
        dns.get("enable").and_then(Yaml::as_bool) == Some(true)
            && dns
                .get("nameserver-policy")
                .and_then(Yaml::as_mapping)
                .is_some_and(|map| !map.is_empty())
    })
}

fn domain_node(node: &Json) -> bool {
    node.get("server")
        .or_else(|| node.pointer("/peers/0/address"))
        .and_then(Json::as_str)
        .is_some_and(|s| s.parse::<IpAddr>().is_err())
}

// Proxy servers are not client destinations. The pinned source core treats
// the exact node address specially, but a rooted spelling can go upstream
// and a case variant can fail to connect. Never fold those paths together.
fn local_node(node: &Json) -> Result<bool, ImpactCode> {
    if node.get("detour").is_some() {
        return Ok(false);
    }
    let address = node
        .get("server")
        .or_else(|| node.pointer("/peers/0/address"));
    match address.and_then(Json::as_str) {
        Some("localhost") => Ok(true),
        Some(name) if name.trim_end_matches('.').eq_ignore_ascii_case("localhost") => Err(LOST),
        _ => Ok(false),
    }
}

// Unlike proxy nodes, resolver hostnames are case-insensitive in mihomo.
// A root dot explicitly goes through bootstrap. A detour can delegate the
// name to another peer, so do not assume that peer has our hosts table.
fn local_upstream(host: &str, detour: bool) -> Result<bool, ImpactCode> {
    if !host.trim_end_matches('.').eq_ignore_ascii_case("localhost") {
        return Ok(false);
    }
    if detour || host.ends_with("..") {
        return Err(LOST);
    }
    Ok(!host.ends_with('.'))
}

fn local_dial() -> Json {
    json!({"server":"local-hosts","strategy":"ipv4_only"})
}

fn bind_local_nodes(source: &Yaml, output: &mut Json) -> Result<(), ImpactCode> {
    let native = native_tags(source);
    for section in ["outbounds", "endpoints"] {
        for node in output
            .get_mut(section)
            .and_then(Json::as_array_mut)
            .into_iter()
            .flatten()
        {
            if local_node(node)? {
                if native.contains(node.get("tag").and_then(Json::as_str).ok_or(LOST)?)
                    || node
                        .pointer("/domain_resolver/strategy")
                        .is_some_and(|v| v == "ipv6_only")
                {
                    return Err(LOST);
                }
                node.as_object_mut()
                    .ok_or(LOST)?
                    .insert("domain_resolver".to_owned(), local_dial());
            }
        }
    }
    Ok(())
}

fn native_tags(source: &Yaml) -> BTreeSet<&str> {
    source
        .get("proxies")
        .and_then(Yaml::as_sequence)
        .into_iter()
        .flatten()
        .filter(|v| v.get("type").and_then(Yaml::as_str) == Some(crate::canonical::NATIVE_TYPE))
        .filter_map(|v| v.get("name")?.as_str())
        .collect()
}

fn resolver_tag(node: &Json) -> Option<&str> {
    let value = node.get("domain_resolver")?;
    value.as_str().or_else(|| value.get("server")?.as_str())
}

// Incoming DNS questions and internal hostname lookups have independent
// defaults in Mihomo. A global dns.strategy would also alter the other path.
fn inbound_guards(source: &Yaml, dns: &Yaml) -> Result<Vec<Json>, ImpactCode> {
    let aaaa = !v4_only(source)
        && dns
            .get("ipv6")
            .map_or(Ok(false), |v| v.as_bool().ok_or(LOST))?;
    let hosts = dns
        .get("use-hosts")
        .map_or(Ok(true), |v| v.as_bool().ok_or(LOST))?;
    let mut origins = Vec::new();
    if listener(source)?.is_some() {
        origins.push(json!({"inbound":["dns-in"]}));
    }
    if source
        .get("tun")
        .and_then(|t| t.get("enable"))
        .and_then(Yaml::as_bool)
        == Some(true)
    {
        origins.push(json!({"inbound":["tun-in"],"port":[53]}));
    }
    let mut guards = Vec::new();
    // Only inbound questions use dns.use-hosts. These guards precede both
    // synthesis and split policies. The built-in host has no AAAA record.
    for mut origin in origins {
        if !aaaa || hosts {
            let mut empty = json!({"query_type":["AAAA"],"action":"predefined","rcode":"NOERROR"});
            let fields = empty.as_object_mut().ok_or(LOST)?;
            fields.extend(origin.as_object().ok_or(LOST)?.clone());
            if aaaa {
                fields.insert("domain".to_owned(), json!(LOCAL));
            }
            guards.push(empty);
        }
        if hosts {
            let fields = origin.as_object_mut().ok_or(LOST)?;
            fields.insert("domain".to_owned(), json!(LOCAL));
            fields.insert("query_type".to_owned(), json!(["A"]));
            fields.insert("server".to_owned(), json!("local-hosts"));
            guards.push(origin);
        }
    }
    Ok(guards)
}

fn v4_only(source: &Yaml) -> bool {
    source.get("ipv6").and_then(Yaml::as_bool) == Some(false)
}

pub(super) fn resolve(source: &Yaml) -> Json {
    if v4_only(source) {
        json!({"domain":LOCAL,"invert":true,"action":"resolve","strategy":"ipv4_only"})
    } else {
        json!({"domain":LOCAL,"invert":true,"action":"resolve"})
    }
}

pub(super) fn direct_resolve(v4: bool) -> Json {
    let predicate = json!([{"clash_mode":"direct"}, {"domain":LOCAL,"invert":true}]);
    if v4 {
        json!({"type":"logical","mode":"and","rules":predicate,"action":"resolve","strategy":"ipv4_only"})
    } else {
        json!({"type":"logical","mode":"and","rules":predicate,"action":"resolve"})
    }
}

fn dial(source: &Yaml, server: &str) -> Json {
    if v4_only(source) {
        json!({"server":server,"strategy":"ipv4_only"})
    } else {
        json!(server)
    }
}

fn restrict_dials(source: &Yaml, output: &mut Json) -> Result<(), ImpactCode> {
    let plain = json!({"action":"resolve"});
    for rule in output
        .pointer_mut("/route/rules")
        .and_then(Json::as_array_mut)
        .ok_or(LOST)?
    {
        if rule == &plain {
            *rule = resolve(source);
        }
    }
    for server in output
        .pointer_mut("/dns/servers")
        .and_then(Json::as_array_mut)
        .ok_or(LOST)?
    {
        let address = server
            .get("server")
            .and_then(Json::as_str)
            .unwrap_or_default();
        if local_upstream(address, server.get("detour").is_some())? {
            server
                .as_object_mut()
                .ok_or(LOST)?
                .insert("domain_resolver".to_owned(), local_dial());
        } else if let Some(resolver) = server.get_mut("domain_resolver") {
            *resolver = dial(source, resolver.as_str().ok_or(LOST)?);
        }
    }
    Ok(())
}

// A default dial resolver bypasses the DNS rules. The converter puts its
// bootstrap or node-only resolver there. Restrict it to proxy hostnames and
// let the DNS router resolve split-policy destinations before direct dialing.
pub(super) fn scope_resolvers(source: &Yaml, output: &mut Json) -> Result<(), ImpactCode> {
    restrict_dials(source, output)?;
    let Some(dns) = source
        .get("dns")
        .filter(|v| v.get("enable").and_then(Yaml::as_bool) == Some(true))
    else {
        let default = output
            .pointer_mut("/route/default_domain_resolver")
            .ok_or(LOST)?;
        *default = dial(source, default.as_str().ok_or(LOST)?);
        return Ok(());
    };
    prioritize(dns, output)?;
    let guards = inbound_guards(source, dns)?;
    if !guards.is_empty() {
        output
            .get_mut("dns")
            .and_then(Json::as_object_mut)
            .ok_or(LOST)?
            .entry("rules")
            .or_insert_with(|| json!([]))
            .as_array_mut()
            .ok_or(LOST)?
            .splice(0..0, guards);
    }
    let main = output
        .pointer("/dns/final")
        .and_then(Json::as_str)
        .ok_or(LOST)?
        .to_owned();
    let default = output
        .pointer_mut("/route/default_domain_resolver")
        .ok_or(LOST)?;
    let proxy = default.as_str().ok_or(LOST)?.to_owned();
    *default = dial(source, &main);
    let dedicated = !strings(dns.get("proxy-server-nameserver"))?.is_empty();
    let native = native_tags(source);
    for key in ["outbounds", "endpoints"] {
        for node in output
            .get_mut(key)
            .and_then(Json::as_array_mut)
            .into_iter()
            .flatten()
        {
            if !domain_node(node)
                || node.get("detour").is_some()
                || node
                    .get("tag")
                    .and_then(Json::as_str)
                    .is_some_and(|name| native.contains(name))
            {
                continue;
            }
            let tag = if dedicated { &proxy } else { &main };
            if let Some(server) = node.pointer_mut("/domain_resolver/server") {
                *server = json!(tag);
            } else if dedicated {
                node.as_object_mut()
                    .ok_or(LOST)?
                    .insert("domain_resolver".to_owned(), dial(source, tag));
            }
        }
    }
    if split_policy(source) {
        let terminal = output.pointer("/route/final").and_then(Json::as_str) == Some("DIRECT");
        let modes = super::fallback::mode_section(output)?;
        let unsafe_global = direct_paths(output)?.contains("GLOBAL")
            && output
                .pointer("/experimental/clash_api/default_mode")
                .and_then(Json::as_str)
                != Some("global");
        let rules = output
            .pointer_mut("/route/rules")
            .and_then(Json::as_array_mut)
            .ok_or(LOST)?;
        // Do not advertise an unsafe mode even to a client that bypasses
        // the host's policy check. Preserve the selector for Rule traffic.
        if unsafe_global {
            rules.splice(modes.start + 1..modes.end, [super::fallback::rule_guard()]);
        }
        rules.insert(modes.start, direct_resolve(v4_only(source)));
        let resolve = resolve(source);
        if terminal && !rules.contains(&resolve) {
            rules.push(resolve);
        }
    }
    Ok(())
}

fn direct_paths(output: &Json) -> Result<BTreeSet<&str>, ImpactCode> {
    let mut parents = BTreeMap::<&str, Vec<&str>>::new();
    let mut direct = Vec::new();
    for node in output
        .get("outbounds")
        .and_then(Json::as_array)
        .ok_or(LOST)?
    {
        let tag = node.get("tag").and_then(Json::as_str).ok_or(LOST)?;
        if node.get("type").and_then(Json::as_str) == Some("direct") {
            direct.push(tag);
        }
        for member in node
            .get("outbounds")
            .and_then(Json::as_array)
            .into_iter()
            .flatten()
        {
            parents
                .entry(member.as_str().ok_or(LOST)?)
                .or_default()
                .push(tag);
        }
    }
    let mut reachable = BTreeSet::new();
    while let Some(tag) = direct.pop() {
        if reachable.insert(tag) {
            direct.extend(parents.remove(tag).unwrap_or_default());
        }
    }
    Ok(reachable)
}

// Until a mixed selector can be tied to an authenticated live choice,
// resolving it eagerly could disclose a proxied destination. Require an
// earlier unconditional resolution or refuse this mode/path.
fn check_split_routes(source: &Yaml, output: &Json) -> Result<(), ImpactCode> {
    let rules = output
        .pointer("/route/rules")
        .and_then(Json::as_array)
        .ok_or(LOST)?;
    let start = super::fallback::mode_section(output)?.start;
    if rules.get(start) != Some(&direct_resolve(v4_only(source))) {
        return Err(LOST);
    }
    let reachable = direct_paths(output)?;
    let modes = super::fallback::ModePolicy::read(output)?;
    if modes.allows("global") == reachable.contains("GLOBAL") {
        return Err(LOST);
    }
    // Rule must be safe even if the controller starts in Direct. Direct
    // already has a mandatory resolution before its dispatch. Global can
    // only be advertised when no selection can reach a direct outbound.
    let resolve = resolve(source);
    for rule in rules {
        if rule.get("clash_mode").is_some() {
            continue;
        }
        if rule == &resolve {
            return Ok(());
        }
        if rule
            .get("outbound")
            .and_then(Json::as_str)
            .is_some_and(|name| reachable.contains(name))
        {
            return Err(LOST);
        }
    }
    if output
        .pointer("/route/final")
        .and_then(Json::as_str)
        .is_some_and(|name| reachable.contains(name))
    {
        return Err(LOST);
    }
    Ok(())
}

impl BoundRules {
    pub fn audit_dns(&self) -> Result<(), ImpactCode> {
        let source = &self.managed.0.source;
        let output = &self.managed.0.output;
        let actual = output.get("dns").ok_or(LOST)?;
        if !split_policy(source) {
            let start = super::fallback::mode_section(output)?.start;
            let first = output
                .pointer("/route/rules")
                .and_then(Json::as_array)
                .and_then(|v| v.get(start))
                .ok_or(LOST)?;
            if first.get("action").is_some() {
                return Err(LOST);
            }
        }
        if source.get("ipv6").is_some_and(|v| !v.is_bool()) {
            return Err(LOST);
        }
        for item in ["outbounds", "endpoints"]
            .into_iter()
            .filter_map(|k| output.get(k)?.as_array())
            .flatten()
        {
            if local_node(item)? {
                if item.get("domain_resolver") != Some(&local_dial()) {
                    return Err(LOST);
                }
            } else if v4_only(source) {
                if let Some(entry) = item.get("domain_resolver") {
                    if entry != &dial(source, resolver_tag(item).ok_or(LOST)?) {
                        return Err(LOST);
                    }
                }
            }
        }
        let resolver = output
            .pointer("/route/default_domain_resolver")
            .ok_or(LOST)?;
        let Some(dns) = source
            .get("dns")
            .filter(|node| node.get("enable").and_then(Yaml::as_bool) != Some(false))
        else {
            let servers = vec![json!({"type":"local","tag":"dns-local"}), local_server()];
            if resolver != &dial(source, "dns-local")
                || actual != &json!({"servers":servers,"final":"dns-local"})
            {
                return Err(LOST);
            }
            return Ok(());
        };
        // Never accept ignored fallback or policy instructions on the basis
        // of a syntactically valid resolver alone.
        if dns.get("enable").and_then(Yaml::as_bool) != Some(true)
            || dns
                .get("respect-rules")
                .is_some_and(|v| v.as_bool() != Some(false))
            || !strings(dns.get("fallback"))?.is_empty()
            || !strings(dns.get("direct-nameserver"))?.is_empty()
            || dns.get("proxy-server-nameserver-policy").is_some()
            || source.get("hosts").is_some()
        {
            return Err(LOST);
        }
        let targets = self.managed.0.public_tags();
        let mut servers = Servers {
            tags: BTreeMap::new(),
            targets,
            expected: Vec::new(),
            bootstrap: None,
            source,
        };
        if let Some(url) = single_resolver(dns.get("default-nameserver"))? {
            servers.bootstrap = Some(servers.server(url)?);
        }
        let main = servers.server(single_resolver(dns.get("nameserver"))?.ok_or(LOST)?)?;
        let proxy = match single_resolver(dns.get("proxy-server-nameserver"))? {
            Some(url) => Some(servers.server(url)?),
            None => None,
        };
        let mut rules = inbound_guards(source, dns)?;
        rules.extend(policies(&mut servers, dns)?);
        servers.expected.push(local_server());
        let mut expected = json!({"servers":servers.expected,"final":main});
        let fields = expected.as_object_mut().ok_or(LOST)?;
        if !rules.is_empty() {
            fields.insert("rules".to_owned(), json!(rules));
        }
        if actual != &expected || resolver != &dial(source, &main) {
            return Err(LOST);
        }
        for node in ["outbounds", "endpoints"]
            .into_iter()
            .filter_map(|k| output.get(k)?.as_array())
            .flatten()
        {
            if node.get("type").and_then(Json::as_str) == Some("direct")
                && node.get("domain_resolver").is_some()
            {
                return Err(LOST);
            }
            if domain_node(node) && node.get("detour").is_none() && !local_node(node)? {
                let expected_tag = proxy.as_deref().unwrap_or(&main);
                if resolver_tag(node).unwrap_or(&main) != expected_tag
                    || (proxy.is_none() && split_policy(source))
                {
                    return Err(LOST);
                }
            }
        }
        if split_policy(source) {
            check_split_routes(source, output)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mixed_subtree_globs_are_never_literal_suffixes() -> Result<(), ImpactCode> {
        for pattern in ["+.*.FoO.invalid", ".*.FoO.invalid", ".bar.*.invalid"] {
            assert_eq!(policy_members(pattern), Err(LOST));
            assert_eq!(matchers(&[pattern], "private"), Err(LOST));
            for mode in ["whitelist", "blacklist"] {
                let dns = serde_yaml::from_str(&format!(
                    "fake-ip-filter-mode: {mode}\nfake-ip-filter: ['{pattern}']"
                ))
                .map_err(|_e| LOST)?;
                assert_eq!(synthesis(&dns), Err(LOST));
            }
        }
        Ok(())
    }

    #[test]
    fn fake_address_filters_fold_only_domain_labels() -> Result<(), ImpactCode> {
        for mode in ["whitelist", "blacklist"] {
            let dns: Yaml = serde_yaml::from_str(&format!(
                "fake-ip-filter-mode: {mode}\nfake-ip-filter: ['FoO.invalid', '+.BaR.test', '*.UP.invalid', 'rule-set:ServerA']"
            )).map_err(|_e| LOST)?;
            let [rule, services] = synthesis(&dns)?.ok_or(LOST)?;
            assert_eq!(services.pointer("/rules/1"), rule.pointer("/rules/1"));
            let filter = rule.pointer("/rules/1").ok_or(LOST)?;
            assert_eq!(filter.get("domain"), Some(&json!(["foo.invalid"])));
            assert_eq!(filter.get("domain_suffix"), Some(&json!(["bar.test"])));
            assert_eq!(
                filter.get("domain_regex"),
                Some(&json!([r"^[^.]+\.up\.invalid$"]))
            );
            assert_eq!(filter.get("rule_set"), Some(&json!(["ServerA"])));
            assert_eq!(filter.get("invert").is_some(), mode == "blacklist");
        }
        Ok(())
    }
}
