//! Mihomo skips a matching rule if its target cannot carry the datagram.
//! A failed dial in sing-box would instead consume it. Never hard-code the
//! next action: the remaining rules still decide where the packet goes.
use serde_json::{json, Value};
use std::collections::BTreeMap;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Support {
    Tcp,
    Both,
    Unknown,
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
                // QUIC and WireGuard based protocols always relay datagrams.
                Some("direct" | "block" | "hysteria" | "hysteria2" | "tuic" | "wireguard") => {
                    Support::Both
                }
                Some(protocol)
                    if super::super::paths::OPT_IN_DATAGRAMS
                        .iter()
                        .any(|&(_, kind)| protocol == kind) =>
                {
                    match node.get("network") {
                        Some(network) if network == "tcp" => Support::Tcp,
                        None if protocol != "socks"
                            || node.get("version").and_then(Value::as_str) == Some("5") =>
                        {
                            Support::Both
                        }
                        _ => Support::Unknown,
                    }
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
            .is_some_and(|support| *support != Support::Both)
    }

    pub(in crate::singbox) fn accepts_udp(&self, target: &str) -> bool {
        matches!(target, "REJECT" | "REJECT-DROP") || self.0.get(target) == Some(&Support::Both)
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
            Support::Unknown => return None,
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
