//! Compile a matched primary and helper from the same immutable source. No I/O,
//! port allocation, launch authorization or automatic selection happens here.
mod activation;
mod selection;
use super::{render, NativeOutbound, NativeTrust};
use crate::{
    bridge::{assign_nodes, Assignment, BridgeMap, NodeFacts, SourceId},
    canonical::{analyze_dependencies, target_form, Projection, VARIANT_KEYS},
    BuildFeatures, Canonical, KernelKind, Mihomo, NativeConfig,
};
pub use activation::{DialGate, DialQuery};
use serde_json::{json, Value as Json};
use serde_yaml::Value as Yaml;
use sha2::{Digest as _, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    net::IpAddr,
};

/// Only indices and reason codes may cross the diagnostic boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BridgeIssue {
    Source,
    Mapping,
    DynamicPolicy,
    AutomaticGroup(usize),
    Assignment(usize, crate::bridge::UnavailableReason),
    Translation(render::TranslationIssue),
    Destination(usize),
    Delivery,
}

/// The host must revalidate the generation, build and authorization, then check
/// both byte strings before use. No serialization or Debug for these secrets.
pub struct BridgePlan {
    source_revision: [u8; 32],
    build: BuildFeatures,
    primary: Vec<u8>,
    helper: Vec<u8>,
    bindings: BridgeMap,
    gate: Option<DialGate>,
    assignments: BTreeMap<SourceId, Assignment>,
}

impl BridgePlan {
    #[must_use]
    pub const fn build(&self) -> &BuildFeatures {
        &self.build
    }

    #[must_use]
    pub fn primary(&self) -> &[u8] {
        &self.primary
    }

    #[must_use]
    pub fn helper(&self) -> &[u8] {
        &self.helper
    }

    #[must_use]
    pub const fn bindings(&self) -> &BridgeMap {
        &self.bindings
    }

    #[must_use]
    pub const fn assignments(&self) -> &BTreeMap<SourceId, Assignment> {
        &self.assignments
    }

    #[must_use]
    pub fn matches(&self, source: &str, build: &BuildFeatures) -> bool {
        self.build == *build
            && self.source_revision == <[u8; 32]>::from(Sha256::digest(source.as_bytes()))
    }

    /// Structural assignments only, before native projection can strip a
    /// node. Never evidence of an installed, authorized or ready helper.
    /// Repeat on the final runtime document during paired preparation.
    pub fn classify_source(
        document: &Yaml,
        primary: Mihomo,
        authorized: bool,
    ) -> Result<BTreeMap<SourceId, Assignment>, BridgeIssue> {
        let nodes = document
            .get("proxies")
            .and_then(Yaml::as_sequence)
            .ok_or(BridgeIssue::Source)?;
        let assignments = classify(nodes, primary, authorized)?;
        if assignments
            .values()
            .any(|a| !matches!(a, Assignment::Primary { .. }))
        {
            validate_policy(document)?;
            if nodes.iter().any(|node| node.get("dialer-proxy").is_some()) {
                return Err(BridgeIssue::DynamicPolicy);
            }
        }
        Ok(assignments)
    }

    /// Only for the ordinary, TCP-only primary. The first rule must explicitly
    /// reject UDP, since a primary can otherwise skip an unsupported UDP path
    /// and continue to a later rule. Refuse TUN and dynamic group membership.
    pub fn compile(
        source: &str,
        primary: Mihomo,
        build: &BuildFeatures,
        authorized: bool,
        trust: NativeTrust,
        bindings: BridgeMap,
    ) -> Result<Self, BridgeIssue> {
        if build.identity.kind != KernelKind::SingBox || bindings.helper() != build.identity.kind {
            return Err(BridgeIssue::Mapping);
        }
        let mut document: Yaml =
            serde_yaml::from_str(source).map_err(|_error| BridgeIssue::Source)?;
        let assignments = Self::classify_source(&document, primary, authorized)?;
        analyze_dependencies(&document, &[], &[]).map_err(|_impact| BridgeIssue::Source)?;
        let nodes = document
            .get_mut("proxies")
            .and_then(Yaml::as_sequence_mut)
            .ok_or(BridgeIssue::Source)?;
        let helper = paired_output(nodes, &assignments, &bindings, build, trust)?;
        NativeConfig::inspect(&helper).map_err(|_issue| BridgeIssue::Delivery)?;
        let bytes = match primary.project(Canonical::Parsed(&document), None) {
            Projection::Identity => {
                let yaml =
                    serde_yaml::to_string(&document).map_err(|_error| BridgeIssue::Delivery)?;
                if serde_yaml::from_str::<Yaml>(&yaml).ok().as_ref() != Some(&document) {
                    return Err(BridgeIssue::Delivery);
                }
                yaml.into_bytes()
            }
            Projection::Derived { bytes, mapping, .. }
                if mapping
                    .iter()
                    .enumerate()
                    .all(|(i, item)| item.target_index == Some(i)) =>
            {
                bytes
            }
            Projection::Blocked { .. } | Projection::Derived { .. } => {
                return Err(BridgeIssue::Delivery)
            }
        };
        Ok(Self {
            source_revision: Sha256::digest(source.as_bytes()).into(),
            build: build.clone(),
            primary: bytes,
            helper,
            bindings,
            gate: None,
            assignments,
        })
    }
}

fn validate_policy(document: &Yaml) -> Result<(), BridgeIssue> {
    let root = document.as_mapping().ok_or(BridgeIssue::Source)?;
    if [
        "<<",
        "proxy-providers",
        "sub-rules",
        "tunnels",
        "listeners",
        "interface-name",
        "routing-mark",
    ]
    .iter()
    .any(|key| root.contains_key(*key))
        || root.get("mode").is_some_and(|m| m.as_str() != Some("rule"))
        || root
            .get("tun")
            .is_some_and(|v| v.get("enable").and_then(Yaml::as_bool) != Some(false))
        || !matches!(
            root.get("rules")
                .and_then(Yaml::as_sequence)
                .and_then(|items| items.first())
                .and_then(Yaml::as_str),
            Some("NETWORK,UDP,REJECT" | "NETWORK,UDP,REJECT-DROP")
        )
    {
        return Err(BridgeIssue::DynamicPolicy);
    }
    if let Some(groups) = root.get("proxy-groups") {
        for (index, group) in groups
            .as_sequence()
            .ok_or(BridgeIssue::Source)?
            .iter()
            .enumerate()
        {
            let fields = group.as_mapping().ok_or(BridgeIssue::Source)?;
            if group.get("type").and_then(Yaml::as_str) != Some("select")
                || fields.keys().any(|key| {
                    !matches!(
                        key.as_str(),
                        Some("name" | "type" | "proxies" | "icon" | "hidden")
                    )
                })
                || group
                    .get("proxies")
                    .and_then(Yaml::as_sequence)
                    .is_none_or(Vec::is_empty)
            {
                return Err(BridgeIssue::AutomaticGroup(index));
            }
        }
    }
    Ok(())
}

fn classify(
    nodes: &[Yaml],
    primary: Mihomo,
    authorized: bool,
) -> Result<BTreeMap<SourceId, Assignment>, BridgeIssue> {
    let mut facts = BTreeMap::new();
    for (index, node) in nodes.iter().enumerate() {
        if node.get("<<").is_some() {
            return Err(BridgeIssue::DynamicPolicy);
        }
        let kind = node
            .get("type")
            .and_then(Yaml::as_str)
            .ok_or(BridgeIssue::Source)?;
        let native = !primary
            .unsupported_proxy_types()
            .iter()
            .any(|t| kind.eq_ignore_ascii_case(t));
        // An unused target variant must never invalidate a native primary node.
        let form = if native {
            std::borrow::Cow::Borrowed(node)
        } else {
            target_form(node, KernelKind::SingBox.id()).ok_or(BridgeIssue::Source)?
        };
        let remote = form.get("outbound").unwrap_or(&form);
        let address = remote
            .get("server")
            .and_then(Yaml::as_str)
            .and_then(|s| s.parse::<IpAddr>().ok());
        facts.insert(
            SourceId::proxy_slot(index).ok_or(BridgeIssue::Mapping)?,
            NodeFacts {
                primary_supported: native,
                helper_supported: matches!(kind, "naive" | "x-native"),
                chain_closed: remote.get("detour").is_none() && form.get("dialer-proxy").is_none(),
                dns_owned: address.is_some_and(|ip| {
                    let canonical = ip.to_canonical();
                    !canonical.is_unspecified()
                        && !canonical.is_loopback()
                        && !canonical.is_multicast()
                }),
                udp_verified: form
                    .get("udp")
                    .is_none_or(|udp| udp.as_bool() == Some(false)),
                tun_loop_free: true, // validate_policy disallows TUN; the host must also recheck runtime mode.
            },
        );
    }
    Ok(assign_nodes(
        KernelKind::Mihomo,
        KernelKind::SingBox,
        authorized,
        &facts,
    ))
}

fn paired_output(
    nodes: &mut [Yaml],
    assignments: &BTreeMap<SourceId, Assignment>,
    bindings: &BridgeMap,
    build: &BuildFeatures,
    trust: NativeTrust,
) -> Result<Vec<u8>, BridgeIssue> {
    let mut ports = BTreeSet::new();
    let mut secrets = BTreeSet::new();
    let mut inbounds = Vec::new();
    let mut routes = Vec::new();
    let mut selected = Vec::new();
    let mut indices = Vec::new();
    for (index, node) in nodes.iter_mut().enumerate() {
        let id = SourceId::proxy_slot(index).ok_or(BridgeIssue::Mapping)?;
        let entry = bindings.entry_for_proxy(index);
        match assignments.get(&id).ok_or(BridgeIssue::Mapping)? {
            Assignment::Primary { .. } if entry.is_none() => continue,
            Assignment::Primary { .. } => return Err(BridgeIssue::Mapping),
            Assignment::Unavailable { reason } => {
                return Err(BridgeIssue::Assignment(index, *reason))
            }
            Assignment::Helper { .. } => {}
        }
        let ingress = entry.ok_or(BridgeIssue::Mapping)?;
        if ingress.udp()
            || ingress.password().len() < 32
            || !ports.insert(ingress.port())
            || !secrets.insert(ingress.password())
        {
            return Err(BridgeIssue::Mapping);
        }
        let tag = format!("bridge-in-{index}");
        let outbound = format!("bridge-out-{index}");
        let user = ingress.username();
        let secret = ingress.password();
        let port = ingress.port();
        inbounds.push(json!({
            "type": "socks", "listen": "127.0.0.1", "listen_port": port,
            "tag": tag, "users": [{"username": user, "password": secret}]
        }));
        routes.push(json!({"inbound":[tag],"network":"tcp","action":"route","outbound":outbound}));
        let name = node
            .get("name")
            .and_then(Yaml::as_str)
            .ok_or(BridgeIssue::Source)?;
        let local = serde_yaml::to_value(json!({
            "name": name, "type": "socks5", "server": "127.0.0.1", "port": port,
            "username": user, "password": secret, "udp": false
        }))
        .map_err(|_error| BridgeIssue::Delivery)?;
        selected.push(std::mem::replace(node, local));
        indices.push(index);
    }
    if selected.len() != bindings.entries().count() {
        return Err(BridgeIssue::Mapping);
    }
    let outbounds = translate_nodes(&selected, &indices, build, trust)?;
    routes.push(json!({"action":"reject"}));
    serde_json::to_vec(&json!({
        "log": {"disabled": true}, "inbounds": inbounds, "outbounds": outbounds,
        "route": {"rules": routes}
    }))
    .map_err(|_error| BridgeIssue::Delivery)
}

fn translate_nodes(
    nodes: &[Yaml],
    indices: &[usize],
    build: &BuildFeatures,
    trust: NativeTrust,
) -> Result<Vec<Json>, BridgeIssue> {
    let mut source = serde_yaml::Mapping::new();
    source.insert(Yaml::from("proxies"), Yaml::Sequence(nodes.to_vec()));
    let text = serde_yaml::to_string(&source).map_err(|_error| BridgeIssue::Source)?;
    let converted = render::translate(&text, build, render::Providers::default(), trust)
        .map_err(BridgeIssue::Translation)?;
    let mut by_tag = BTreeMap::new();
    for outbound in converted
        .output
        .get("outbounds")
        .and_then(Json::as_array)
        .ok_or(BridgeIssue::Delivery)?
    {
        let tag = outbound
            .get("tag")
            .and_then(Json::as_str)
            .ok_or(BridgeIssue::Delivery)?;
        if by_tag.insert(tag, outbound).is_some() {
            return Err(BridgeIssue::Delivery);
        }
    }
    let mut outbounds = Vec::with_capacity(nodes.len());
    for (node, &index) in nodes.iter().zip(indices) {
        let issue = BridgeIssue::Destination(index);
        let name = node.get("name").and_then(Yaml::as_str).ok_or(issue)?;
        let mut outbound = (*by_tag.get(name).ok_or(issue)?).clone();
        if !verified(node, &outbound, trust) {
            return Err(issue);
        }
        outbound
            .as_object_mut()
            .ok_or(issue)?
            .insert("tag".to_owned(), json!(format!("bridge-out-{index}")));
        outbounds.push(outbound);
    }
    Ok(outbounds)
}

fn verified(node: &Yaml, outbound: &Json, trust: NativeTrust) -> bool {
    if outbound.get("detour").is_some()
        || outbound.get("domain_resolver").is_some()
        || outbound
            .get("server_port")
            .and_then(Json::as_u64)
            .is_none_or(|port| port == 0 || port > 65535)
    {
        return false;
    }
    if node.get("type").and_then(Yaml::as_str) == Some("x-native") {
        return matches!(
            outbound.get("type").and_then(Json::as_str),
            Some("http" | "socks" | "naive")
        ) && NativeOutbound::preserve(node, trust)
            .is_ok_and(|native| native.into_body() == *outbound);
    }
    let Some(form) = target_form(node, KernelKind::SingBox.id()) else {
        return false;
    };
    let Some(fields) = form.as_mapping() else {
        return false;
    };
    if fields.keys().any(|key| {
        !key.as_str().is_some_and(|k| {
            VARIANT_KEYS.contains(&k)
                || matches!(
                    k,
                    "name" | "type" | "server" | "port" | "username" | "password" | "sni" | "udp"
                )
        })
    }) {
        return false;
    }
    form.get("type").and_then(Yaml::as_str) == Some("naive")
        && outbound.get("type").and_then(Json::as_str) == Some("naive")
        && form.get("port").and_then(Yaml::as_u64)
            == outbound.get("server_port").and_then(Json::as_u64)
        && outbound.pointer("/tls/enabled").and_then(Json::as_bool) == Some(true)
        && [
            ("server", "/server"),
            ("username", "/username"),
            ("password", "/password"),
            ("sni", "/tls/server_name"),
        ]
        .iter()
        .all(
            |(key, pointer)| match (form.get(*key), outbound.pointer(pointer)) {
                (Some(Yaml::String(expected)), Some(Json::String(actual))) => expected == actual,
                (None, None) => true,
                _ => false,
            },
        )
}

#[cfg(test)]
mod tests {
    #![allow(clippy::indexing_slicing)]
    use super::*;
    use crate::{bridge::BridgeEntry, Feature, Flavor};

    const SOURCE: &str = "proxies:
  - {name: main, type: http, server: 192.0.2.10, port: 8080}
  - {name: extra, type: naive, server: 192.0.2.20, port: 443, username: demo, password: hidden, sni: edge.invalid}
  - {name: private, type: x-native, kernel: sing-box, outbound: {type: http, server: '2001:db8::10', server_port: 8888}}
proxy-groups: [{name: team, type: select, proxies: [main, extra, private]}]
rules: ['NETWORK,UDP,REJECT','DOMAIN,test.invalid,extra','MATCH,team']
";

    fn build() -> Result<BuildFeatures, BridgeIssue> {
        let mut observed = render::tests::build("1.14.10").map_err(BridgeIssue::Translation)?;
        observed.advertised = Some(vec![Feature::NaiveOutbound]);
        Ok(observed)
    }

    fn bindings(slots: [(usize, u16, char); 2]) -> Result<BridgeMap, BridgeIssue> {
        let entries = slots
            .into_iter()
            .map(|(index, port, key)| {
                BridgeEntry::new(
                    port,
                    format!("user{index}"),
                    key.to_string().repeat(32),
                    false,
                )
                .map(|entry| (index, entry))
                .ok_or(BridgeIssue::Mapping)
            })
            .collect::<Result<Vec<_>, _>>()?;
        BridgeMap::new(KernelKind::SingBox, entries).ok_or(BridgeIssue::Mapping)
    }

    fn prepare(text: &str) -> Result<BridgePlan, BridgeIssue> {
        BridgePlan::compile(
            text,
            Mihomo::default(),
            &build()?,
            true,
            NativeTrust::ApprovedSnapshot,
            bindings([(1, 18081, 'a'), (2, 18082, 'b')])?,
        )
    }

    #[test]
    fn multi_ua_reassigns_only_the_new_node_before_projection(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use crate::canonical::graft::{Base, Issue};
        let original = "dns: {enable: true, use-hosts: false, use-system-hosts: false, proxy-server-nameserver: [192.0.2.53]}\nproxies: [{name: home, type: http, server: 192.0.2.10, port: 80}]\nproxy-groups: [{name: team, type: select, proxies: [home]}]\nrules: ['NETWORK,UDP,REJECT', 'MATCH,team']\n";
        let second = r#"{"outbounds":[{"type":"naive","tag":"home","server":"192.0.2.20","server_port":443,"username":"demo","password":"private","tls":{"enabled":true,"server_name":"edge.invalid"}}]}"#;
        let merge = |base: &str, extra: &str| {
            Base::parse(base.to_owned())?
                .with_federation(Some(Mihomo::default()))
                .graft_variants(extra)
        };
        let (_, no_resolver) = original.split_once('\n').ok_or("fixture")?;
        assert!(matches!(merge(no_resolver, second), Err(Issue::Conflict)));
        let native = r#"{"outbounds":[{"type":"http","tag":"peer","server":"192.0.2.20","server_port":80}]}"#;
        assert_eq!(merge(no_resolver, native)?.added, 1);
        let merged = merge(original, second)?;
        assert_eq!(merged.added, 1);
        let source: Yaml = serde_yaml::from_str(&merged.text)?;
        assert_eq!(source["proxies"][1]["x-origin"], "sing-box");
        let entry = BridgeEntry::new(18081, "user".into(), "a".repeat(32), false).ok_or("entry")?;
        let map = BridgeMap::new(KernelKind::SingBox, [(1, entry)]).ok_or("mapping")?;
        let features = build().map_err(|_issue| "fixture")?;
        let compiled = BridgePlan::compile(
            &merged.text,
            Mihomo::default(),
            &features,
            true,
            NativeTrust::Unconfirmed,
            map,
        )
        .map_err(|issue| format!("{issue:?}"))?;
        let armed = compiled
            .with_dial_gate(18082, [5; 16])
            .map_err(|issue| format!("{issue:?}"))?;
        let primary: Yaml = serde_yaml::from_slice(armed.primary())?;
        let helper: Json = serde_json::from_slice(armed.helper())?;
        assert_eq!(primary["proxies"][0], source["proxies"][0]);
        assert_eq!(primary["proxies"][1]["type"], "socks5");
        assert_eq!(primary["proxy-groups"][0]["proxies"][1], "home 2");
        assert_eq!(primary["rules"], source["rules"]);
        assert_eq!(helper["outbounds"][0]["tag"], "bridge-out-1");
        assert_eq!(helper["outbounds"][0]["server"], "192.0.2.20");
        assert_eq!(helper["outbounds"][0]["tls"]["server_name"], "edge.invalid");
        assert_eq!(
            helper["route"]["rules"][0]["outbound"],
            helper["outbounds"][0]["tag"]
        );
        for invalid in ["127.0.0.1", "::1", "helper.invalid"] {
            assert!(matches!(
                merge(original, &second.replace("192.0.2.20", invalid)),
                Err(Issue::Conflict)
            ));
        }
        for unsafe_policy in [
            original.replace("NETWORK,UDP,REJECT", "NETWORK,UDP,DIRECT"),
            original.replace("select", "fallback"),
            original.replace("use-hosts: false", "use-hosts: true"),
            original.replace("use-system-hosts: false", "use-system-hosts: true"),
            original.replace("enable: true", "enable: false"),
        ] {
            assert!(matches!(
                merge(&unsafe_policy, second),
                Err(Issue::Conflict)
            ));
        }
        Ok(())
    }

    #[test]
    fn paired_delivery_keeps_policy_and_only_replaces_unsupported_nodes() -> Result<(), BridgeIssue>
    {
        let plan = prepare(SOURCE)?;
        assert!(plan.matches(SOURCE, &build()?));
        assert!(!plan.matches(&format!("{SOURCE}# modified"), &build()?));
        let source: Yaml = serde_yaml::from_str(SOURCE).map_err(|_error| BridgeIssue::Source)?;
        let primary: Yaml =
            serde_yaml::from_slice(plan.primary()).map_err(|_error| BridgeIssue::Delivery)?;
        let helper: Json =
            serde_json::from_slice(plan.helper()).map_err(|_error| BridgeIssue::Delivery)?;
        assert_eq!(primary["proxies"][0], source["proxies"][0]);
        assert_eq!(primary["proxy-groups"], source["proxy-groups"]);
        assert_eq!(primary["rules"], source["rules"]);
        assert_eq!(plan.assignments().len(), 3);
        for i in 0..2 {
            let proxy = &primary["proxies"][i + 1];
            let inbound = &helper["inbounds"][i];
            let rule = &helper["route"]["rules"][i];
            assert_eq!(proxy["name"], source["proxies"][i + 1]["name"]);
            assert_eq!(proxy["type"], "socks5");
            assert_eq!(proxy["port"].as_u64(), inbound["listen_port"].as_u64());
            assert_eq!(
                proxy["password"].as_str(),
                inbound["users"][0]["password"].as_str()
            );
            assert_eq!(rule["inbound"][0], inbound["tag"]);
            assert_eq!(rule["outbound"], helper["outbounds"][i]["tag"]);
            assert_eq!(rule["network"], "tcp");
        }
        assert_eq!(helper["outbounds"][0]["server"], "192.0.2.20");
        assert_eq!(helper["outbounds"][1]["server"], "2001:db8::10");
        assert_eq!(helper["route"]["rules"][2], json!({"action":"reject"}));
        assert!(helper.get("dns").is_none() && helper.get("experimental").is_none());
        Ok(())
    }

    #[test]
    fn selection_requires_the_actual_member_and_resolves_live_nested_choices(
    ) -> Result<(), BridgeIssue> {
        let plan = prepare(SOURCE)?;
        let sample = r#"{"proxies":{
            "GLOBAL":{"name":"GLOBAL","provider-name":"","dialer-proxy":"","type":"Selector","all":["team","main"],"now":"main"},
            "team":{"name":"team","provider-name":"","dialer-proxy":"","type":"Selector","all":["main","extra","private"],"now":"extra"},
            "main":{"name":"main","provider-name":"","dialer-proxy":"","type":"Http"},
            "extra":{"name":"extra","provider-name":"","dialer-proxy":"","type":"Socks5"},
            "private":{"name":"private","provider-name":"","dialer-proxy":"","type":"Socks5"}
        }}"#;
        let resolve = |group, member, live: &str| {
            plan.selection_source(group, member, live.as_bytes(), br#"{"providers":{}}"#)
        };
        assert_eq!(resolve("team", "main", sample)?, None);
        assert_eq!(resolve("team", "private", sample)?, SourceId::proxy_slot(2));
        assert_eq!(resolve("GLOBAL", "team", sample)?, SourceId::proxy_slot(1));
        let changed = sample.replace(r#""now":"extra""#, r#""now":"main""#);
        assert_eq!(resolve("GLOBAL", "team", &changed)?, None);
        assert!(resolve("GLOBAL", "private", sample).is_err());
        assert!(resolve("main", "private", sample).is_err());
        assert!(resolve("team", "extra", &sample.replace("Socks5", "Direct")).is_err());
        assert!(resolve("team", "extra", &sample.replace("team", "stale")).is_err());
        Ok(())
    }

    #[test]
    fn private_lookup_cannot_override_existing_resolvers_or_answer_other_questions(
    ) -> Result<(), BridgeIssue> {
        let dns = "dns: {enable: true, use-hosts: false, use-system-hosts: false, proxy-server-nameserver: ['127.0.0.1:1234']}";
        let text = format!("{SOURCE}{dns}");
        let plan = prepare(&text)?.with_dial_gate(19053, [7; 16])?;
        let primary: Yaml =
            serde_yaml::from_slice(plan.primary()).map_err(|_error| BridgeIssue::Delivery)?;
        assert_eq!(primary["proxies"][0]["server"], "192.0.2.10");
        assert_eq!(
            primary["dns"]["proxy-server-nameserver"][0],
            "127.0.0.1:1234"
        );
        let host = primary["proxies"][1]["server"]
            .as_str()
            .ok_or(BridgeIssue::Delivery)?;
        assert_eq!(
            primary["dns"]["proxy-server-nameserver-policy"][host][0],
            "tcp://127.0.0.1:19053"
        );
        let gate = plan.dial_gate().ok_or(BridgeIssue::Mapping)?;
        let mut wire = vec![18, 52, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0];
        for label in host.split('.') {
            wire.push(u8::try_from(label.len()).map_err(|_error| BridgeIssue::Mapping)?);
            wire.extend_from_slice(label.as_bytes());
        }
        wire.extend([0, 0, 1, 0, 1]);
        let query = gate.query(&wire).ok_or(BridgeIssue::Mapping)?;
        assert_eq!(Some(query.source()), SourceId::proxy_slot(1).as_ref());
        assert_eq!(
            &query.answer(false)[..12],
            &[18, 52, 129, 131, 0, 1, 0, 0, 0, 0, 0, 0]
        );
        let answer = query.answer(true);
        assert_eq!(
            &answer[wire.len()..],
            &[192, 12, 0, 1, 0, 1, 0, 0, 0, 0, 0, 4, 127, 0, 0, 1]
        );
        for i in 2..wire.len() {
            wire[i] ^= 128;
            assert!(gate.query(&wire).is_none());
            wire[i] ^= 128;
        }
        assert!(prepare(&text)?.with_dial_gate(18081, [7; 16]).is_err());
        assert!(prepare(SOURCE)?.with_dial_gate(19053, [7; 16]).is_err());
        for setting in [
            "use-hosts: true",
            "use-hosts: false, proxy-server-nameserver-policy: {}",
        ] {
            assert!(prepare(&text.replace("use-hosts: false", setting))?
                .with_dial_gate(19053, [7; 16])
                .is_err());
        }
        Ok(())
    }

    #[test]
    fn reject_unsafe_fallback_dns_udp_tun_chains_and_mapping_reuse() {
        for (key, replacement) in [
            ("select", "fallback"),
            ("select", "url-test"),
            ("select", "select, include-all: true"),
            ("192.0.2.20", "node.invalid"),
            ("192.0.2.20", "'::ffff:127.0.0.1'"),
            ("NETWORK,UDP,REJECT", "NETWORK,UDP,DIRECT"),
            ("type: naive", "type: naive, udp: true"),
            ("type: naive", "type: naive, dialer-proxy: main"),
            ("server_port: 8888", "server_port: 8888, detour: main"),
            ("proxies:\n", "tun: {enable: true}\nproxies:\n"),
        ] {
            assert!(prepare(&SOURCE.replace(key, replacement)).is_err(), "{key}");
        }
        let make = |slots| {
            BridgePlan::compile(
                SOURCE,
                Mihomo::default(),
                &build()?,
                true,
                NativeTrust::ApprovedSnapshot,
                bindings(slots)?,
            )
        };
        for slots in [
            [(1, 1080, 'a'), (2, 1080, 'b')],
            [(1, 1080, 'a'), (2, 1081, 'a')],
            [(0, 1080, 'a'), (2, 1081, 'b')],
            [(1, 1080, 'a'), (4, 1081, 'b')],
        ] {
            assert!(make(slots).is_err());
        }
    }

    #[test]
    fn requires_observed_feature_trust_and_explicit_authorization() -> Result<(), BridgeIssue> {
        let unverified = render::tests::build("1.14.10").map_err(BridgeIssue::Translation)?;
        for (primary, observed, authorized, trust) in [
            (
                Mihomo::default(),
                unverified,
                true,
                NativeTrust::ApprovedSnapshot,
            ),
            (
                Mihomo::default(),
                build()?,
                false,
                NativeTrust::ApprovedSnapshot,
            ),
            (Mihomo::default(), build()?, true, NativeTrust::Unconfirmed),
            (
                Mihomo {
                    flavor: Flavor::Alpha,
                },
                build()?,
                true,
                NativeTrust::ApprovedSnapshot,
            ),
        ] {
            assert!(BridgePlan::compile(
                SOURCE,
                primary,
                &observed,
                authorized,
                trust,
                bindings([(1, 18081, 'a'), (2, 18082, 'b')])?
            )
            .is_err());
        }
        Ok(())
    }
}
