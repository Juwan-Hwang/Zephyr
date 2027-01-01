//! Mihomo skips a matching rule if its target cannot carry the datagram.
//! A failed dial in sing-box would instead consume it. Never hard-code the
//! next action: the remaining rules still decide where the packet goes.
use serde_json::{json, Value};
use std::collections::BTreeMap;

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

pub(in crate::singbox) struct Networks<'a>(BTreeMap<&'a str, Support>);

impl<'a> Networks<'a> {
    // Membership and leaf properties are checked against the source in the
    // path audit. Propagate only membership, never the dialer's capabilities.
    // A shared subtree is evaluated once, even in a deeply nested graph.
    pub(in crate::singbox) fn collect(output: &'a Value) -> Self {
        let mut parents = BTreeMap::<&str, Vec<&str>>::new();
        let mut remaining = BTreeMap::new();
        let mut ready = Vec::new();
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
                Some("direct" | "block") => Support::Both,
                // QUIC and WireGuard based protocols relay datagrams unless a
                // native outbound narrows its network.
                Some("hysteria" | "hysteria2" | "tuic" | "wireguard") => {
                    declared(node.get("network"), Support::Both)
                }
                Some(protocol)
                    if super::super::paths::OPT_IN_DATAGRAMS
                        .iter()
                        .any(|&(_, kind)| protocol == kind) =>
                {
                    let default = if protocol != "socks"
                        || node.get("version").and_then(Value::as_str) == Some("5")
                    {
                        Support::Both
                    } else {
                        Support::Unknown
                    };
                    declared(node.get("network"), default)
                }
                _ => Support::Unknown,
            };
            ready.push((tag, support));
        }
        let mut result = BTreeMap::new();
        while let Some((tag, support)) = ready.pop() {
            result.insert(tag, support);
            for parent in parents.remove(tag).into_iter().flatten() {
                let Some((count, partial)) = remaining.get_mut(parent) else {
                    continue;
                };
                let combined = if partial.is_some_and(|seen| seen != support) {
                    Support::Unknown
                } else {
                    support
                };
                *partial = Some(combined);
                *count -= 1;
                if *count == 0 {
                    ready.push((parent, combined));
                }
            }
        }
        Self(result)
    }

    /// A known outbound whose datagram support is missing or not provable.
    pub(in crate::singbox) fn lacks_udp(&self, target: &str) -> bool {
        self.0
            .get(target)
            .is_some_and(|support| !matches!(support, Support::Both | Support::Udp))
    }

    pub(in crate::singbox) fn accepts_udp(&self, target: &str) -> bool {
        matches!(target, "REJECT" | "REJECT-DROP")
            || matches!(self.0.get(target), Some(Support::Both | Support::Udp))
    }

    pub(super) fn restrict(&self, rule: &mut Value) -> Option<()> {
        let Some(target) = rule.get("outbound").and_then(Value::as_str) else {
            return Some(());
        };
        if rule.get("network") == Some(&json!(["tcp"])) {
            return Some(());
        }
        match self.0.get(target)? {
            Support::Both => return Some(()),
            // A rule to a datagram-only target is left to the ordered audit.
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
        ]});
        let set = networks(&output);
        assert!(set.accepts_udp("h"));
        assert!(set.accepts_udp("s-both"));
        // A datagram-only fallback keeps its UDP.
        for tag in ["v-udp", "h-udp"] {
            assert!(set.accepts_udp(tag) && !set.lacks_udp(tag), "{tag}");
        }
        for tag in ["h-tcp", "t-tcp", "s4-both", "v4-udp", "v-odd"] {
            assert!(set.lacks_udp(tag), "{tag}");
        }
    }
}
