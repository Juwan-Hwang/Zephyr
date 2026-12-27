//! Managed imports have no authority over listeners, the controller, local
//! files, or system settings. Only modelled, replayable routing is accepted.
use super::{checked, proxy_value, Config, Issue, Mapping, Protocol, SourceFormat, Value};
use serde_json::Value as Json;
use std::collections::BTreeMap;
use submorph::model::{Group, GroupKind, Matcher, Rule};

fn group_value(group: &Group) -> Result<Value, Issue> {
    if group.members.is_empty()
        || !matches!(
            group.kind,
            GroupKind::Select
                | GroupKind::UrlTest
                | GroupKind::Fallback
                | GroupKind::LoadBalance { .. }
        )
    {
        return Err(Issue::Primary);
    }
    let mut fields = Mapping::new();
    fields.insert("name".into(), group.name.clone().into());
    fields.insert("type".into(), group.kind.clash_type().into());
    fields.insert(
        "proxies".into(),
        serde_yaml::to_value(&group.members).map_err(|_e| Issue::Replay)?,
    );
    if let GroupKind::LoadBalance {
        strategy: Some(strategy),
    } = &group.kind
    {
        fields.insert("strategy".into(), strategy.clone().into());
    }
    if let Some(url) = &group.url {
        fields.insert("url".into(), url.clone().into());
    }
    for (key, value) in [
        ("interval", group.interval),
        ("timeout", group.timeout),
        ("tolerance", group.tolerance),
    ] {
        if let Some(number) = value {
            fields.insert(key.into(), number.into());
        }
    }
    if let Some(lazy) = group.lazy {
        fields.insert("lazy".into(), lazy.into());
    }
    Ok(Value::Mapping(fields))
}

// A skipped condition on a direct route can turn a narrow exception into a
// bypass. Check the source keys as well as the downstream IR round trip.
fn route_rule(rule: &Json) -> bool {
    let Some(fields) = rule.as_object() else {
        return false;
    };
    let reject = rule.get("action").and_then(Json::as_str) == Some("reject");
    let mut conditions = 0;
    for (key, value) in fields {
        match key.as_str() {
            "action" if reject || value == "route" => (),
            "outbound" if !reject && value.is_string() => (),
            "method" if reject && (value == "drop" || value == "default") => (),
            "domain" | "domain_suffix" | "domain_keyword" | "ip_cidr" | "network" => {
                let valid = |item: &Json| {
                    item.as_str().is_some_and(|s| {
                        !(s.trim().is_empty()
                            || s.contains(',')
                            || (key == "domain_suffix" && s.starts_with('.')))
                    })
                };
                if !valid(value)
                    && !value
                        .as_array()
                        .is_some_and(|items| !items.is_empty() && items.iter().all(valid))
                {
                    return false;
                }
                conditions += 1;
            }
            _ => return false,
        }
    }
    conditions == 1 && (reject || fields.contains_key("outbound"))
}

fn singbox(text: &str, config: &mut Config) -> Result<(), Issue> {
    let json: Json = serde_json::from_str(text).map_err(|_invalid| Issue::Primary)?;
    if !json.as_object().is_some_and(|map| {
        map.keys()
            .all(|k| matches!(k.as_str(), "outbounds" | "route" | "log"))
    }) {
        return Err(Issue::Primary);
    }
    let outbounds = json
        .get("outbounds")
        .and_then(Json::as_array)
        .ok_or(Issue::Primary)?;
    let mut tags = BTreeMap::new();
    for node in outbounds {
        let tag = node
            .get("tag")
            .and_then(Json::as_str)
            .ok_or(Issue::Primary)?;
        let ty = node
            .get("type")
            .and_then(Json::as_str)
            .ok_or(Issue::Primary)?;
        let name = match ty {
            "direct" | "block" => {
                if node.as_object().is_none_or(|o| o.len() != 2) {
                    return Err(Issue::Primary);
                }
                if ty == "direct" {
                    "DIRECT"
                } else {
                    "REJECT"
                }
            }
            "shadowtls" | "dns" => return Err(Issue::Primary),
            _ => tag,
        };
        if tag.trim().is_empty() || tags.insert(tag, name).is_some() {
            return Err(Issue::Conflict);
        }
        if let Some(default) = node.get("default") {
            if !node
                .get("outbounds")
                .and_then(Json::as_array)
                .is_some_and(|members| members.contains(default))
            {
                return Err(Issue::Primary);
            }
        }
    }
    if let Some(route) = json.get("route") {
        let fields = route.as_object().ok_or(Issue::Primary)?;
        if fields
            .keys()
            .any(|key| !matches!(key.as_str(), "rules" | "final"))
            || fields.get("rules").is_some_and(|rules| {
                rules
                    .as_array()
                    .is_none_or(|items| !items.iter().all(route_rule))
            })
        {
            return Err(Issue::Primary);
        }
        if let Some(target) = fields.get("final") {
            if !tags.contains_key(target.as_str().ok_or(Issue::Primary)?) {
                return Err(Issue::Primary);
            }
            return Ok(());
        }
    }
    // Without route.final sing-box sends unmatched traffic to its first outbound.
    let first = outbounds
        .first()
        .and_then(|o| o.get("tag"))
        .and_then(Json::as_str)
        .ok_or(Issue::Primary)?;
    config.rules.push(Rule {
        matcher: Matcher::Match,
        target: (*tags.get(first).ok_or(Issue::Primary)?).to_owned(),
        no_resolve: false,
        src: false,
        raw: String::new(),
    });
    Ok(())
}

/// Convert only managed node and policy data. Raw execution remains a local,
/// explicitly authorized operation.
/// # Errors
/// Reject unsupported policies, dropped fields or any difference on replay.
pub fn managed_subscription(raw: &str) -> Result<String, Issue> {
    let text = raw.trim_start_matches('\u{feff}').trim();
    let (mut config, diagnostics) =
        submorph::parse_bytes(text.as_bytes(), &submorph::ParseOptions::default())
            .map_err(|_error| Issue::Primary)?;
    if !diagnostics.is_empty()
        || config.proxies.is_empty()
        || config.dns.is_some()
        || !config.hosts.is_empty()
        || !config.rule_providers.is_empty()
        || !config.proxy_providers.is_empty()
        || config.tun.is_some()
    {
        return Err(Issue::Primary);
    }
    if config.source == SourceFormat::SingBox {
        singbox(text, &mut config)?;
    } else if !matches!(config.source, SourceFormat::Surge | SourceFormat::Loon) {
        return Err(Issue::Primary);
    }
    let mut nodes = Vec::new();
    for proxy in &config.proxies {
        if !super::remote_node(proxy)
            || matches!(proxy.protocol, Protocol::Other { .. } | Protocol::Direct)
            || proxy.variants.is_some()
        {
            return Err(Issue::Primary);
        }
        let mut node = proxy_value(proxy)?;
        node.as_mapping_mut()
            .ok_or(Issue::Replay)?
            .insert("x-origin".into(), config.source.id().into());
        nodes.push(node);
    }
    let groups = config
        .groups
        .iter()
        .map(group_value)
        .collect::<Result<Vec<_>, _>>()?;
    let mut rules = Vec::new();
    for rule in &config.rules {
        if matches!(
            rule.matcher,
            Matcher::Other(..) | Matcher::SubRule(..) | Matcher::RuleSet(_)
        ) {
            return Err(Issue::Primary);
        }
        rules.push(Value::String(submorph::output::mihomo::rule_text(rule)));
    }
    let mut root = Mapping::new();
    for (key, list) in [
        ("proxies", nodes),
        ("proxy-groups", groups),
        ("rules", rules),
    ] {
        if !list.is_empty() {
            root.insert(key.into(), Value::Sequence(list));
        }
    }
    let mut clean = Value::Mapping(root.clone());
    zephyr_core::config::sanitizer::remove_dangerous_keys_internal_pub(&mut clean, false);
    if clean != Value::Mapping(root) {
        return Err(Issue::Replay);
    }
    let yaml = serde_yaml::to_string(&clean).map_err(|_e| Issue::Replay)?;
    let (_, replay) = checked(&yaml)?;
    let policy = |rule: &Rule| {
        (
            rule.matcher.clone(),
            rule.target.clone(),
            rule.src,
            rule.no_resolve,
        )
    };
    if config.proxies != replay.proxies
        || config.groups != replay.groups
        || !config
            .rules
            .iter()
            .map(policy)
            .eq(replay.rules.iter().map(policy))
    {
        return Err(Issue::Replay);
    }
    Ok(yaml)
}
