//! Mihomo skips a matching rule if its target cannot carry the datagram.
//! A failed dial in sing-box would instead consume it. Never hard-code the
//! next action: the remaining rules still decide where the packet goes.
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Support {
    Tcp,
    /// A native outbound restricted to datagrams.
    Udp,
    Both,
    Unknown,
}

// An absent network, or both networks listed, keeps the protocol default.
// A single network narrows it; anything else cannot be proved.
fn declared(field: Option<&Value>, default: Support) -> Support {
    let Some(network) = field else {
        return default;
    };
    let mut names: Vec<&str> = match network {
        Value::String(name) => vec![name.as_str()],
        Value::Array(items) => items.iter().filter_map(Value::as_str).collect(),
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::Object(_) => {
            return Support::Unknown
        }
    };
    if network
        .as_array()
        .is_some_and(|items| items.len() != names.len())
    {
        return Support::Unknown;
    }
    names.sort_unstable();
    match names.as_slice() {
        ["tcp"] => Support::Tcp,
        ["udp"] if default == Support::Both => Support::Udp,
        ["tcp", "udp"] => default,
        _ => Support::Unknown,
    }
}

// A selector's datagram behavior follows the member selected at run time.
// Only what every member carries is provable. UDP shared by datagram-only
// and dual members stays; TCP reaching such a group is refused separately.
// Members that differ on UDP leave the group unproved.
fn common(first: Support, second: Support) -> Support {
    match (first, second) {
        (Support::Udp, Support::Both) | (Support::Both, Support::Udp) => Support::Udp,
        _ if first == second => first,
        _ => Support::Unknown,
    }
}

// A rule, or a conjunction with a datagram-only part, matches only UDP.
fn only_udp(rule: &Value) -> bool {
    if rule
        .get("invert")
        .is_some_and(|invert| invert != &json!(false))
    {
        return false;
    }
    rule.get("network") == Some(&json!(["udp"]))
        || (rule.get("type").and_then(Value::as_str) == Some("logical")
            && rule.get("mode").and_then(Value::as_str) == Some("and")
            && rule
                .get("rules")
                .and_then(Value::as_array)
                .is_some_and(|parts| parts.iter().any(only_udp)))
}

pub(in crate::singbox) struct Networks<'a>(
    BTreeMap<&'a str, Support>,
    /// Targets that are, or can select, a datagram-only outbound.
    BTreeSet<&'a str>,
);

impl<'a> Networks<'a> {
    // Membership and leaf properties are checked against the source in the
    // path audit. Propagate only membership, never the dialer's capabilities.
    // A shared subtree is evaluated once, even in a deeply nested graph.
    pub(in crate::singbox) fn collect(output: &'a Value) -> Self {
        let mut parents = BTreeMap::<&str, Vec<&str>>::new();
        let mut remaining = BTreeMap::new();
        let mut ready = Vec::new();
        let mut narrowed = BTreeSet::new();
        for node in ["outbounds", "endpoints"]
            .into_iter()
            .filter_map(|key| output.get(key)?.as_array())
            .flatten()
        {
            let Some(tag) = node.get("tag").and_then(Value::as_str) else {
                continue;
            };
            let support = match node.get("type").and_then(Value::as_str) {
                Some("selector" | "urltest") => {
                    if let Some(members) = node.get("outbounds").and_then(Value::as_array) {
                        remaining.insert(tag, (members.len(), None));
                        for member in members.iter().filter_map(Value::as_str) {
                            parents.entry(member).or_default().push(tag);
                        }
                    }
                    continue;
                }
                Some("http") => Support::Tcp,
                Some("direct") => declared(node.get("network"), Support::Both),
                Some("block") => Support::Both,
                // QUIC based protocols relay datagrams unless a native outbound
                // narrows its network.
                // WireGuard stays unproved: Mihomo relays its UDP only on opt-in.
                Some("hysteria" | "hysteria2" | "tuic") => {
                    declared(node.get("network"), Support::Both)
                }
                Some(protocol)
                    if super::super::paths::OPT_IN_DATAGRAMS
                        .iter()
                        .any(|&(_, kind)| protocol == kind) =>
                {
                    // sing-box speaks SOCKS5 when the version is omitted or empty.
                    let default = if protocol != "socks"
                        || node
                            .get("version")
                            .is_none_or(|version| matches!(version.as_str(), Some("" | "5")))
                    {
                        Support::Both
                    } else {
                        Support::Unknown
                    };
                    declared(node.get("network"), default)
                }
                _ => Support::Unknown,
            };
            // A declared datagram-only outbound cannot take TCP, even where
            // its UDP support itself is not proved.
            if support != Support::Udp
                && declared(node.get("network"), Support::Both) == Support::Udp
            {
                narrowed.insert(tag);
            }
            ready.push((tag, support));
        }
        let mut result = BTreeMap::new();
        let mut datagram_only = narrowed;
        while let Some((tag, support)) = ready.pop() {
            result.insert(tag, support);
            let reaches = support == Support::Udp || datagram_only.contains(tag);
            if reaches {
                datagram_only.insert(tag);
            }
            for parent in parents.remove(tag).into_iter().flatten() {
                if reaches {
                    datagram_only.insert(parent);
                }
                let Some((count, partial)) = remaining.get_mut(parent) else {
                    continue;
                };
                let combined = partial.map_or(support, |seen| common(seen, support));
                *partial = Some(combined);
                *count -= 1;
                if *count == 0 {
                    ready.push((parent, combined));
                }
            }
        }
        Self(result, datagram_only)
    }

    /// A datagram-only outbound, or a group that can select one, cannot take
    /// the TCP that reaches a terminal route.
    pub(in crate::singbox) fn datagram_only(&self, target: &str) -> bool {
        self.1.contains(target)
    }

    /// A known target that no datagram-only outbound can be selected for.
    pub(in crate::singbox) fn carries_tcp(&self, target: &str) -> bool {
        matches!(target, "REJECT" | "REJECT-DROP")
            || (self.0.contains_key(target) && !self.datagram_only(target))
    }

    pub(in crate::singbox) fn accepts_udp(&self, target: &str) -> bool {
        matches!(target, "REJECT" | "REJECT-DROP")
            || matches!(self.0.get(target), Some(Support::Both | Support::Udp))
    }

    pub(super) fn restrict(&self, rule: &mut Value) -> Option<()> {
        let Some(target) = rule.get("outbound").and_then(Value::as_str) else {
            return Some(());
        };
        let support = self.0.get(target).copied();
        // Only an explicit datagram rule fits a datagram-only target.
        if support == Some(Support::Udp) {
            return only_udp(rule).then_some(());
        }
        // Anything else that can reach a datagram-only outbound is unproved.
        if self.datagram_only(target) {
            return None;
        }
        if rule.get("network") == Some(&json!(["tcp"])) {
            return (!self.datagram_only(target)).then_some(());
        }
        match support? {
            Support::Both => return Some(()),
            Support::Udp | Support::Unknown => return None,
            Support::Tcp => {}
        }
        let fields = rule.as_object_mut()?;
        if fields.contains_key("network") || fields.contains_key("rules") {
            // Intersect with the original expression. Overwriting a UDP
            // predicate would incorrectly divert TCP to this outbound.
            let target = fields.remove("outbound")?;
            let original = rule.take();
            *rule = json!({"type":"logical", "mode":"and", "outbound":target,
                "rules":[{"network":["tcp"]}, original]});
        } else {
            fields.insert("network".to_owned(), json!(["tcp"]));
        }
        Some(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn networks(outbound: &Value) -> Networks<'_> {
        Networks::collect(outbound)
    }

    #[test]
    fn declared_networks_narrow_only_to_tcp() {
        let output = json!({"outbounds": [
            {"tag": "h", "type": "hysteria2"},
            {"tag": "h-tcp", "type": "hysteria2", "network": "tcp"},
            {"tag": "t-tcp", "type": "tuic", "network": ["tcp"]},
            {"tag": "s-both", "type": "socks", "version": "5", "network": ["udp", "tcp"]},
            {"tag": "s4-both", "type": "socks", "version": "4", "network": ["tcp", "udp"]},
            {"tag": "v-udp", "type": "vless", "network": "udp"},
            {"tag": "h-udp", "type": "hysteria2", "network": ["udp"]},
            {"tag": "v4-udp", "type": "socks", "version": "4", "network": "udp"},
            {"tag": "v-odd", "type": "vless", "network": ["tcp", 1]},
            {"tag": "wg", "type": "wireguard"},
            {"tag": "g-udp", "type": "selector", "outbounds": ["v-udp", "direct"]},
            {"tag": "g-mixed", "type": "selector", "outbounds": ["h-tcp", "direct"]},
            {"tag": "g-none", "type": "selector", "outbounds": ["h-tcp", "v-udp"]},
            {"tag": "s-udp", "type": "socks", "network": "udp"},
            {"tag": "s-empty-udp", "type": "socks", "version": "", "network": "udp"},
            {"tag": "s4-udp", "type": "socks", "version": "4", "network": "udp"},
            {"tag": "direct", "type": "direct"},
        ]});
        let set = networks(&output);
        assert!(set.accepts_udp("h"));
        assert!(set.accepts_udp("s-both"));
        // A datagram-only fallback keeps its UDP.
        for tag in ["v-udp", "h-udp", "g-udp"] {
            assert!(set.accepts_udp(tag), "{tag}");
        }
        for tag in [
            "h-tcp", "t-tcp", "s4-both", "v4-udp", "v-odd", "wg", "g-mixed", "g-none", "missing",
        ] {
            assert!(!set.accepts_udp(tag), "{tag}");
        }
        // Members that disagree on UDP leave the group unproved.
        assert!(matches!(set.0.get("g-udp"), Some(Support::Udp)));
        for tag in ["g-mixed", "g-none"] {
            assert!(matches!(set.0.get(tag), Some(Support::Unknown)), "{tag}");
        }
        assert!(set.datagram_only("v-udp") && !set.datagram_only("direct"));
        for tag in ["g-udp", "g-none"] {
            assert!(set.datagram_only(tag), "{tag}");
        }
        assert!(!set.datagram_only("g-mixed"));
        assert!(set.carries_tcp("g-mixed") && set.carries_tcp("REJECT"));
        assert!(!set.carries_tcp("missing") && !set.carries_tcp("g-udp"));
        for tag in ["s-udp", "s-empty-udp", "s4-udp"] {
            assert!(set.datagram_only(tag), "{tag}");
        }
        assert!(set.accepts_udp("s-empty-udp") && !set.accepts_udp("s4-udp"));
        assert_eq!(
            set.restrict(&mut json!({"network": ["tcp"], "outbound": "g-none"})),
            None
        );
        assert_eq!(
            set.restrict(&mut json!({"network": ["tcp"], "outbound": "g-mixed"})),
            Some(())
        );
    }

    #[test]
    fn datagram_only_targets_take_only_datagram_rules() {
        let output = json!({"outbounds": [{"tag": "u", "type": "vless", "network": "udp"}]});
        let set = Networks::collect(&output);
        let mut udp = json!({"network": ["udp"], "outbound": "u"});
        assert_eq!(set.restrict(&mut udp), Some(()));
        assert_eq!(udp, json!({"network": ["udp"], "outbound": "u"}));
        assert_eq!(
            set.restrict(&mut json!({"port": [53], "outbound": "u"})),
            None
        );
        let mut stun = json!({"type": "logical", "mode": "and", "outbound": "u",
            "rules": [{"network": ["udp"]}, {"port": [3478]}]});
        assert_eq!(set.restrict(&mut stun), Some(()));
        let mut either = json!({"type": "logical", "mode": "or", "outbound": "u",
            "rules": [{"network": ["udp"]}, {"port": [3478]}]});
        assert_eq!(set.restrict(&mut either), None);
        let mut inverted = json!({"network": ["udp"], "invert": true, "outbound": "u"});
        assert_eq!(set.restrict(&mut inverted), None);
        let mut inner = json!({"type": "logical", "mode": "and", "outbound": "u",
            "rules": [{"network": ["udp"], "invert": true}, {"port": [3478]}]});
        assert_eq!(set.restrict(&mut inner), None);
        let output = json!({"outbounds": [
            {"tag": "d", "type": "direct", "network": "udp"},
            {"tag": "g", "type": "selector", "outbounds": ["u", "d"]},
            {"tag": "n", "type": "selector", "outbounds": ["u", "x"]},
            {"tag": "x", "type": "http"},
        ]});
        let more = Networks::collect(&output);
        for target in ["d", "g"] {
            assert!(more.datagram_only(target), "{target}");
            assert_eq!(
                more.restrict(&mut json!({"port": [53], "outbound": target})),
                None
            );
        }
        assert_eq!(
            more.restrict(&mut json!({"network": ["udp"], "outbound": "n"})),
            None
        );
        let mut tcp = json!({"network": ["tcp"], "outbound": "u"});
        assert_eq!(set.restrict(&mut tcp), None);
    }
}
