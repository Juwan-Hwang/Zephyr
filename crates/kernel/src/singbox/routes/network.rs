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

    /// A datagram-only native outbound, or a group that can select one. No
    /// route, listener or mode may send traffic to it.
    pub(in crate::singbox) fn datagram_only(&self, target: &str) -> bool {
        self.1.contains(target)
    }

    pub(in crate::singbox) fn accepts_udp(&self, target: &str) -> bool {
        matches!(target, "REJECT" | "REJECT-DROP") || self.0.get(target) == Some(&Support::Both)
    }

    pub(super) fn restrict(&self, rule: &mut Value) -> Option<()> {
        let Some(target) = rule.get("outbound").and_then(Value::as_str) else {
            return Some(());
        };
        let support = self.0.get(target).copied();
        // A datagram-only outbound, or a group that can select one, stays
        // unproved: no route to it is accepted, as before.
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
        assert!(set.accepts_udp("s-both") && set.accepts_udp("REJECT"));
        for tag in [
            "h-tcp", "t-tcp", "s4-both", "v4-udp", "v-odd", "wg", "g-mixed", "g-none", "missing",
            "v-udp", "h-udp", "g-udp", "s-udp",
        ] {
            assert!(!set.accepts_udp(tag), "{tag}");
        }
        // Members that disagree leave the group unproved.
        for tag in ["g-mixed", "g-none"] {
            assert!(matches!(set.0.get(tag), Some(Support::Unknown)), "{tag}");
        }
        for tag in [
            "v-udp",
            "h-udp",
            "g-udp",
            "g-none",
            "s-udp",
            "s-empty-udp",
            "s4-udp",
        ] {
            assert!(set.datagram_only(tag), "{tag}");
        }
        for tag in ["direct", "g-mixed", "h", "missing"] {
            assert!(!set.datagram_only(tag), "{tag}");
        }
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
    fn datagram_only_targets_take_no_route() {
        let output = json!({"outbounds": [
            {"tag": "u", "type": "vless", "network": "udp"},
            {"tag": "d", "type": "direct", "network": "udp"},
            {"tag": "g", "type": "selector", "outbounds": ["u", "direct"]},
            {"tag": "direct", "type": "direct"},
        ]});
        let set = Networks::collect(&output);
        for target in ["u", "d", "g"] {
            assert!(set.datagram_only(target), "{target}");
            for rule in [
                json!({"network": ["udp"], "outbound": target}),
                json!({"network": ["tcp"], "outbound": target}),
                json!({"port": [53], "outbound": target}),
            ] {
                let mut rule = rule;
                assert_eq!(set.restrict(&mut rule), None, "{target}");
            }
        }
    }
}
