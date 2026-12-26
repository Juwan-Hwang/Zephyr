//! Validate the target before entering global mode. Choosing DIRECT explicitly
//! via the selector is separate from adopting an implicit controller default.
use super::ClashDialect;
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Deserialize)]
struct Proxies {
    #[serde(deserialize_with = "super::unique")]
    proxies: BTreeMap<String, Entry>,
}

#[derive(Deserialize)]
struct Entry {
    name: String,
    #[serde(rename = "type")]
    kind: String,
    all: Option<Vec<String>>,
    now: Option<String>,
    #[serde(rename = "dialer-proxy")]
    dialer: Option<String>,
}

/// A proposed change requires another authenticated read after selection.
/// Only a confirmed path may be used to activate global mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GlobalRoute {
    Select,
    Confirmed,
}

impl ClashDialect {
    /// Check membership, the actual selected branch and any mandatory dialers.
    /// For automatic groups all possible branches must remain proxy routes.
    /// A missing member or an ambiguous sample cannot authorize a switch.
    #[must_use]
    pub fn global_route(self, response: &[u8], requested: Option<&str>) -> Option<GlobalRoute> {
        if self != Self::Mihomo {
            return None;
        }
        let Proxies { proxies } = serde_json::from_slice(response).ok()?;
        let global = proxies.get("GLOBAL")?;
        if global.name != "GLOBAL"
            || global.kind != "Selector"
            || global.dialer.as_deref() != Some("")
        {
            return None;
        }
        let selected = global.now.as_deref()?;
        let target = requested.unwrap_or(selected);
        if !global.contains(target) || !global.contains(selected) {
            return None;
        }
        let mut checked = BTreeSet::new();
        verify(&proxies, target, &mut BTreeSet::new(), &mut checked)?;
        Some(if target == selected {
            GlobalRoute::Confirmed
        } else {
            GlobalRoute::Select
        })
    }
}

impl Entry {
    fn contains(&self, member: &str) -> bool {
        !member.is_empty()
            && self
                .all
                .as_ref()
                .is_some_and(|all| all.iter().filter(|item| *item == member).count() == 1)
    }
}

fn verify<'a>(
    entries: &'a BTreeMap<String, Entry>,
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
    if entry.name != name {
        return None;
    }
    let dialer = entry.dialer.as_deref()?;
    if !dialer.is_empty() {
        verify(entries, dialer, visiting, checked)?;
    }
    match entry.kind.as_str() {
        "Selector" => {
            let next = entry.now.as_deref()?;
            if !entry.contains(next) {
                return None;
            }
            verify(entries, next, visiting, checked)?;
        }
        "URLTest" | "Fallback" | "LoadBalance" | "Relay" | "Smart" => {
            let all = entry.all.as_ref()?;
            if all.is_empty()
                || entry
                    .now
                    .as_deref()
                    .is_some_and(|now| !now.is_empty() && !entry.contains(now))
            {
                return None;
            }
            for member in all {
                verify(entries, member, visiting, checked)?;
            }
        }
        kind if entry.all.is_none() && remote_adapter(kind) => {}
        _ => return None,
    }
    visiting.remove(name);
    checked.insert(name);
    Some(())
}

fn remote_adapter(kind: &str) -> bool {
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

    fn sample() -> Value {
        json!({"proxies": {
            "GLOBAL": {"name":"GLOBAL","dialer-proxy":"","type":"Selector","all":["DIRECT","REJECT","G","B"],"now":"DIRECT"},
            "G": {"name":"G","dialer-proxy":"","type":"Selector","now":"A","all":["A","DIRECT"]},
            "A": {"name":"A","dialer-proxy":"B","type":"Socks5"},
            "B": {"name":"B","dialer-proxy":"","type":"Http"},
            "DIRECT": {"name":"DIRECT","dialer-proxy":"","type":"Direct"}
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
        let route = |body: &Value, target| {
            ClashDialect::Mihomo.global_route(body.to_string().as_bytes(), target)
        };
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
        assert_eq!(
            ClashDialect::SingBox.global_route(body.to_string().as_bytes(), None),
            None
        );
        assert!(set_field(&mut body, "GLOBAL", "type", json!("Fallback")));
        assert_eq!(route(&body, None), None);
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
            assert_eq!(
                ClashDialect::Mihomo.global_route(body.to_string().as_bytes(), Some("G")),
                None
            );
        }
    }
}
