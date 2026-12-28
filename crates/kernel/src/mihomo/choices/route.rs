//! Verify the branch that will serve traffic before changing modes. Names
//! here have already been resolved across ordinary and provider entries.
use super::{Choices, Node};
use crate::control::GlobalRoute;
use std::collections::{BTreeMap, BTreeSet};

impl Choices {
    /// Resolve a candidate without changing GLOBAL or any user selector.
    /// Only a chain of plain manual selections can be projected onto a
    /// private leaf selector. Never flatten balancing, a group dialer or an
    /// automatic policy. The host must separately prove listener ownership.
    #[must_use]
    pub fn private_route<'a>(
        &'a self,
        private: &str,
        candidate: &'a str,
    ) -> Option<(&'a str, GlobalRoute)> {
        if private == "GLOBAL"
            || self.nodes.iter().any(|(name, entry)| {
                entry.dialer == private
                    || entry.selected.as_deref() == Some(private)
                    || (name != "GLOBAL"
                        && entry
                            .members
                            .as_ref()
                            .is_some_and(|all| all.iter().any(|member| member == private)))
            })
        {
            return None;
        }
        self.selector_route("GLOBAL", Some(candidate))?;
        let mut leaf = candidate;
        loop {
            if leaf == private {
                return None;
            }
            let node = self.nodes.get(leaf)?;
            if node.members.is_none() {
                return Some((leaf, self.selector_route(private, Some(leaf))?));
            }
            // selector_route has already bounded the path and ruled out cycles.
            if node.kind != "Selector" || !node.dialer.is_empty() {
                return None;
            }
            leaf = node.selected.as_deref()?;
        }
    }

    /// Verify a selector and its exact target. Automatic groups must keep
    /// every possible branch remote. Explicit user DIRECT is a separate act.
    #[must_use]
    pub fn selector_route(&self, group: &str, requested: Option<&str>) -> Option<GlobalRoute> {
        let selector = self.nodes.get(group)?;
        if selector.kind != "Selector" || !selector.dialer.is_empty() {
            return None;
        }
        let selected = selector.selected.as_deref()?;
        let target = requested.unwrap_or(selected);
        if !selector.contains(target) || !selector.contains(selected) {
            return None;
        }
        verify(
            &self.nodes,
            target,
            &mut BTreeSet::from([group]),
            &mut BTreeSet::new(),
        )?;
        Some(if target == selected {
            GlobalRoute::Confirmed
        } else {
            GlobalRoute::Select
        })
    }
}

impl Node {
    fn contains(&self, member: &str) -> bool {
        !member.is_empty()
            && self
                .members
                .as_ref()
                .is_some_and(|all| all.iter().filter(|item| *item == member).count() == 1)
    }
}

fn verify<'a>(
    entries: &'a BTreeMap<String, Node>,
    name: &'a str,
    visiting: &mut BTreeSet<&'a str>,
    checked: &mut BTreeSet<&'a str>,
) -> Option<()> {
    if checked.contains(name) {
        return Some(());
    }
    if visiting.len() >= 64
        || !visiting.insert(name)
        || matches!(name, "GLOBAL" | "DIRECT" | "REJECT" | "PASS" | "COMPATIBLE")
    {
        return None;
    }
    let entry = entries.get(name)?;
    if !entry.dialer.is_empty() {
        verify(entries, &entry.dialer, visiting, checked)?;
    }
    match entry.kind.as_str() {
        "Selector" => {
            let next = entry.selected.as_deref()?;
            if !entry.contains(next) {
                return None;
            }
            verify(entries, next, visiting, checked)?;
        }
        "URLTest" | "Fallback" | "LoadBalance" => {
            for member in entry.members.as_ref()? {
                verify(entries, member, visiting, checked)?;
            }
        }
        kind if entry.members.is_none() && remote_adapter(kind) => {}
        _ => return None,
    }
    visiting.remove(name);
    checked.insert(name);
    Some(())
}

pub(in crate::mihomo) fn remote_adapter(kind: &str) -> bool {
    matches!(
        kind.to_ascii_lowercase().as_str(),
        "socks5"
            | "http"
            | "shadowsocks"
            | "shadowsocksr"
            | "vmess"
            | "vless"
            | "trojan"
            | "snell"
            | "tuic"
            | "hysteria"
            | "hysteria2"
            | "wireguard"
            | "anytls"
            | "ssh"
            | "mieru"
            | "sudoku"
            | "masque"
            | "trusttunnel"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    const CONFIG: &str = "proxy-groups: [{name: G, type: select, proxies: [A, DIRECT]}]";
    fn route(body: &Value, target: Option<&str>) -> Option<GlobalRoute> {
        Choices::read(CONFIG, body.to_string().as_bytes(), br#"{"providers":{}}"#)?
            .selector_route("GLOBAL", target)
    }

    fn sample() -> Value {
        json!({"proxies": {
            "GLOBAL": {"name":"GLOBAL","provider-name":"","dialer-proxy":"","type":"Selector","all":["DIRECT","REJECT","G","B"],"now":"DIRECT"},
            "G": {"name":"G","provider-name":"","dialer-proxy":"","type":"Selector","now":"A","all":["A","DIRECT"]},
            "A": {"name":"A","provider-name":"","dialer-proxy":"B","type":"Socks5"},
            "B": {"name":"B","provider-name":"","dialer-proxy":"","type":"Http"},
            "REJECT": {"name":"REJECT","provider-name":"","dialer-proxy":"","type":"Reject"},
            "DIRECT": {"name":"DIRECT","provider-name":"","dialer-proxy":"","type":"Direct"}
        }})
    }

    fn set_field(body: &mut Value, name: &str, key: &str, value: Value) -> bool {
        body.get_mut("proxies")
            .and_then(Value::as_object_mut)
            .and_then(|proxies| proxies.get_mut(name))
            .and_then(Value::as_object_mut)
            .and_then(|entry| entry.insert(key.to_owned(), value))
            .is_some()
    }

    #[test]
    fn requires_a_real_selector_and_readback_before_entering_global_mode() {
        let mut body = sample();
        assert_eq!(route(&body, None), None);
        assert_eq!(route(&body, Some("A")), None);
        assert_eq!(route(&body, Some("G")), Some(GlobalRoute::Select));
        // A different valid proxy is still the wrong destination.
        assert!(set_field(&mut body, "GLOBAL", "now", json!("B")));
        assert_eq!(route(&body, Some("G")), Some(GlobalRoute::Select));
        assert!(set_field(&mut body, "GLOBAL", "now", json!("G")));
        assert_eq!(route(&body, Some("G")), Some(GlobalRoute::Confirmed));
        assert_eq!(route(&body, None), Some(GlobalRoute::Confirmed));
        assert_eq!(route(&body, Some("DIRECT")), None);
        assert_eq!(route(&body, Some("REJECT")), None);
        assert!(set_field(&mut body, "GLOBAL", "type", json!("Fallback")));
        assert_eq!(route(&body, None), None);
    }

    #[test]
    fn private_route_requires_an_isolated_selector_and_the_same_remote_chain(
    ) -> Result<(), &'static str> {
        let mut body = sample();
        let proxies = body
            .get_mut("proxies")
            .and_then(Value::as_object_mut)
            .ok_or("missing proxies")?;
        proxies.insert(
            "private".to_owned(),
            json!({
                "name":"private", "type":"Selector", "provider-name":"", "dialer-proxy":"",
                "all":["REJECT","A","B"], "now":"REJECT"
            }),
        );
        let read = |body: &Value, group: &str| {
            let config = format!(
                "proxy-groups: [{{name: G, type: {group}, include-all: true}}, {{name: private, type: select, include-all: true}}]"
            );
            let choices =
                Choices::read(&config, body.to_string().as_bytes(), br#"{"providers":{}}"#)?;
            let (leaf, route) = choices.private_route("private", "G")?;
            assert_eq!(leaf, "A");
            Some(route)
        };
        assert_eq!(read(&body, "select"), Some(GlobalRoute::Select));
        let _ = set_field(&mut body, "private", "now", json!("A"));
        assert_eq!(read(&body, "select"), Some(GlobalRoute::Confirmed));
        for (name, key, value) in [
            ("G", "now", json!("DIRECT")),
            ("G", "dialer-proxy", json!("B")),
            ("G", "all", json!(["A", "private"])),
            ("B", "dialer-proxy", json!("private")),
            ("A", "dialer-proxy", json!("DIRECT")),
            ("private", "all", json!(["A", "A"])),
        ] {
            let mut rejected = body.clone();
            let _ = set_field(&mut rejected, name, key, value);
            assert_eq!(read(&rejected, "select"), None);
        }
        let _ = set_field(
            &mut body,
            "GLOBAL",
            "all",
            json!(["DIRECT", "G", "private"]),
        );
        let _ = set_field(&mut body, "GLOBAL", "now", json!("private"));
        assert_eq!(read(&body, "select"), None);
        let _ = set_field(&mut body, "GLOBAL", "now", json!("DIRECT"));
        let _ = set_field(&mut body, "G", "all", json!(["A", "B"]));
        let _ = set_field(&mut body, "G", "type", json!("Fallback"));
        let _ = set_field(&mut body, "G", "fixed", json!(""));
        assert_eq!(read(&body, "fallback"), None);
        Ok(())
    }

    #[test]
    fn provider_identity_is_required_on_every_sample() -> Result<(), &'static str> {
        let mut proxies = sample();
        assert!(set_field(&mut proxies, "GLOBAL", "now", json!("G")));
        assert!(set_field(&mut proxies, "G", "all", json!(["A"])));
        let document = "proxy-groups: [{name: G, type: select, use: [P]}]\nproxy-providers: {P: {type: inline}, Q: {type: inline}}";
        let provider = |name: &str, kind: &str| {
            json!({
                "name": name, "vehicleType":"Inline", "proxies":[{
                    "name":"A", "provider-name":name, "dialer-proxy":"", "type":kind
                }]
            })
        };
        let empty = |name| json!({"name":name,"vehicleType":"Inline","proxies":[]});
        let read = |body: &Value, p: Value, q: Value| {
            let response = json!({"providers":{"P":p,"Q":q}});
            Choices::read(
                document,
                body.to_string().as_bytes(),
                response.to_string().as_bytes(),
            )?
            .selector_route("GLOBAL", Some("G"))
        };
        assert_eq!(read(&proxies, provider("P", "Direct"), empty("Q")), None);
        assert_eq!(read(&proxies, empty("P"), empty("Q")), None);
        proxies
            .get_mut("proxies")
            .and_then(Value::as_object_mut)
            .ok_or("map")?
            .remove("A");
        assert_eq!(
            read(&proxies, provider("P", "Socks5"), empty("Q")),
            Some(GlobalRoute::Confirmed)
        );
        assert_eq!(read(&proxies, provider("P", "Direct"), empty("Q")), None);
        assert_eq!(read(&proxies, empty("P"), provider("Q", "Socks5")), None);
        assert_eq!(
            read(&proxies, provider("P", "Socks5"), provider("Q", "Direct")),
            None
        );
        Ok(())
    }

    #[test]
    fn blocks_unknown_direct_automatic_bypass_and_dialer_cycles() {
        for (name, key, value) in [
            ("G", "type", json!("URLTest")),
            ("G", "type", json!("LoadBalance")),
            ("G", "now", json!("DIRECT")),
            ("G", "all", json!([])),
            ("A", "dialer-proxy", json!("missing")),
            ("B", "type", json!("Direct")),
            ("B", "type", json!("Unknown")),
            ("B", "name", json!("other")),
            ("B", "dialer-proxy", json!("G")),
            ("B", "dialer-proxy", Value::Null),
        ] {
            let mut body = sample();
            assert!(set_field(&mut body, name, key, value));
            assert_eq!(route(&body, Some("G")), None);
        }
    }
}
