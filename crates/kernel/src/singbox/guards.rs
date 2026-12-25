//! Restrict DNS interception to authorized inbounds. Mixed and SOCKS
//! inbounds also need explicit enforcement of mihomo's udp: false.
use crate::ImpactCode;
use serde_json::{json, Value as Json};
use serde_yaml::Value as Yaml;

const LOST: ImpactCode = ImpactCode::ProtectionLost;

fn active(source: &Yaml) -> Result<Option<&Yaml>, ImpactCode> {
    let Some(tun) = source.get("tun") else {
        return Ok(None);
    };
    match tun.get("enable") {
        None => Ok(None),
        Some(value) => Ok(value.as_bool().ok_or(LOST)?.then_some(tun)),
    }
}

// The converter always emits these two rules, even for a source without
// DNS or sniffing. An HTTP Host must not become a numeric dial's route key,
// and a DNS frame on an ordinary proxy must still traverse the source policy.
pub(super) fn remove_unscoped_defaults(output: &mut Json) -> Result<(), ImpactCode> {
    let rules = output
        .pointer_mut("/route/rules")
        .and_then(Json::as_array_mut)
        .ok_or(LOST)?;
    let hijack = rules
        .iter()
        .position(|rule| rule.get("clash_mode").is_some())
        .and_then(|at| at.checked_sub(1))
        .ok_or(LOST)?;
    if rules.first() != Some(&json!({"action":"sniff"}))
        || rules.get(hijack) != Some(&json!({"protocol":"dns","action":"hijack-dns"}))
    {
        return Err(LOST);
    }
    rules.remove(hijack);
    rules.remove(0);
    Ok(())
}

pub(super) fn prefix(source: &Yaml) -> Result<Vec<Json>, ImpactCode> {
    // No equivalent mapping yet for forced domains, protocol-specific
    // ports and override-destination. Do not silently disable user policy.
    if let Some(sniffer) = source.get("sniffer") {
        let config = sniffer.as_mapping().ok_or(LOST)?;
        if config
            .get("enable")
            .is_some_and(|v| v.as_bool() != Some(false))
        {
            return Err(LOST);
        }
    }
    let mut rules = Vec::new();
    if super::dns::listener(source)?.is_some() {
        rules.push(json!({"inbound":["dns-in"],"action":"hijack-dns"}));
    }
    if let Some(tun) = active(source)? {
        let mut udp = false;
        let mut tcp = false;
        for entry in tun
            .get("dns-hijack")
            .and_then(Yaml::as_sequence)
            .ok_or(LOST)?
        {
            match entry.as_str() {
                Some("any:53" | "udp://any:53") => udp = true,
                Some("tcp://any:53") => tcp = true,
                _ => return Err(LOST),
            }
        }
        if !udp || !tcp {
            return Err(LOST);
        }
        rules.push(json!({"inbound":["tun-in"],"port":[53],"action":"hijack-dns"}));
    }
    let mut restricted = Vec::new();
    if let Some(list) = source.get("listeners") {
        for item in list.as_sequence().ok_or(LOST)? {
            if item.get("udp").and_then(Yaml::as_bool) == Some(false)
                && matches!(
                    item.get("type").and_then(Yaml::as_str),
                    Some("mixed" | "socks")
                )
            {
                restricted.push(item.get("name").and_then(Yaml::as_str).ok_or(LOST)?);
            }
        }
    }
    if !restricted.is_empty() {
        rules.push(
            json!({"inbound":restricted,"network":["udp"],"action":"reject","method":"drop"}),
        );
    }
    rules.push(super::dns::local_rule());
    Ok(rules)
}

fn list(tun: &Yaml, key: &str) -> Result<Vec<String>, ImpactCode> {
    match tun.get(key) {
        None => Ok(Vec::new()),
        Some(v) => v
            .as_sequence()
            .ok_or(LOST)?
            .iter()
            .map(|item| {
                item.as_str()
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .ok_or(LOST)
            })
            .collect(),
    }
}

pub(super) fn verify_tun(
    source: &Yaml,
    output: &Json,
    inbounds: &[Json],
) -> Result<bool, ImpactCode> {
    for (key, field) in [
        ("interface-name", "/route/default_interface"),
        ("routing-mark", "/route/default_mark"),
    ] {
        let value = source
            .get(key)
            .map(serde_json::to_value)
            .transpose()
            .map_err(|_error| LOST)?;
        if value.as_ref() != output.pointer(field) {
            return Err(LOST);
        }
    }
    let mut devices = inbounds
        .iter()
        .filter(|node| node.get("type").and_then(Json::as_str) == Some("tun"));
    let actual = devices.next();
    let Some(tun) = active(source)? else {
        return if actual.is_some() {
            Err(LOST)
        } else {
            Ok(false)
        };
    };
    if devices.next().is_some()
        || tun.as_mapping().ok_or(LOST)?.keys().any(|k| {
            !matches!(
                k.as_str(),
                Some(
                    "enable"
                        | "dns-hijack"
                        | "stack"
                        | "auto-route"
                        | "auto-detect-interface"
                        | "strict-route"
                        | "device"
                        | "mtu"
                        | "inet4-address"
                        | "inet6-address"
                        | "route-address"
                        | "route-exclude-address"
                )
            )
        })
    {
        return Err(LOST);
    }
    let boolean = |key: &str, default| {
        tun.get(key)
            .map_or(Ok(default), |v| v.as_bool().ok_or(LOST))
    };
    let detect = boolean("auto-detect-interface", true)?;
    if output
        .pointer("/route/auto_detect_interface")
        .map_or(Ok(false), |v| v.as_bool().ok_or(LOST))?
        != detect
        || (!detect
            && source
                .get("interface-name")
                .and_then(Yaml::as_str)
                .is_none_or(str::is_empty))
    {
        return Err(LOST);
    }
    let mut addresses = list(tun, "inet4-address")?;
    addresses.extend(list(tun, "inet6-address")?);
    if addresses.is_empty() {
        addresses = vec![
            "172.19.0.1/30".to_owned(),
            "fdfe:dcba:9876::1/126".to_owned(),
        ];
    }
    let mut expected = json!({"type":"tun","tag":"tun-in","auto_route":boolean("auto-route",true)?,"address":addresses});
    let fields = expected.as_object_mut().ok_or(LOST)?;
    if let Some(stack) = tun.get("stack") {
        let kind = stack.as_str().ok_or(LOST)?.to_ascii_lowercase();
        if !matches!(kind.as_str(), "mixed" | "gvisor" | "system") {
            return Err(LOST);
        }
        fields.insert("stack".to_owned(), json!(kind));
    }
    if let Some(mtu) = tun.get("mtu") {
        fields.insert("mtu".to_owned(), json!(mtu.as_u64().ok_or(LOST)?));
    }
    if let Some(name) = tun.get("device") {
        fields.insert(
            "interface_name".to_owned(),
            json!(name.as_str().ok_or(LOST)?),
        );
    }
    if tun.get("strict-route").is_some() {
        fields.insert(
            "strict_route".to_owned(),
            json!(boolean("strict-route", false)?),
        );
    }
    for (key, field) in [
        ("route-address", "route_address"),
        ("route-exclude-address", "route_exclude_address"),
    ] {
        let items = list(tun, key)?;
        if !items.is_empty() {
            fields.insert(field.to_owned(), json!(items));
        }
    }
    if actual != Some(&expected) {
        return Err(LOST);
    }
    Ok(true)
}
