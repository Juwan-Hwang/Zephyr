//! Expand a bounded provider snapshot before conversion. Keep the source
//! coordinates of each member so later comparisons never depend on its name.
pub mod plan;
use super::render::TranslationIssue;
use serde_yaml::{Mapping, Value};
use std::collections::{BTreeMap, BTreeSet};

const INVALID: TranslationIssue = TranslationIssue::Provider;
const MAX_BYTES: usize = 32 * 1024 * 1024;
const MAX_NODES: usize = 20_000;
const MAX_EDGES: usize = 250_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProviderNode {
    pub provider: usize,
    pub member: usize,
}

pub(super) struct Expansion {
    pub own: usize,
    pub automatic: Vec<usize>,
    pub origins: BTreeMap<usize, ProviderNode>,
}

impl super::render::Translation {
    // Provider members are scoped to their groups. A generated transport or
    // freshly fetched member cannot repair an unresolved source reference.
    pub(super) fn public_tags(&self) -> BTreeSet<&str> {
        let mut tags = BTreeSet::from(["DIRECT", "GLOBAL"]);
        for (key, count) in [
            ("proxies", self.expansion.own),
            ("proxy-groups", usize::MAX),
        ] {
            tags.extend(
                self.source
                    .get(key)
                    .and_then(Value::as_sequence)
                    .into_iter()
                    .flatten()
                    .take(count)
                    .filter_map(|node| node.get("name")?.as_str()),
            );
        }
        let present: BTreeSet<_> = ["outbounds", "endpoints"]
            .into_iter()
            .filter_map(|key| self.output.get(key)?.as_array())
            .flatten()
            .filter_map(|node| node.get("tag")?.as_str())
            .collect();
        tags.retain(|tag| present.contains(tag));
        tags
    }
}

fn name(node: &Value) -> Result<&str, TranslationIssue> {
    node.get("name")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or(INVALID)
}

fn nodes(body: &[u8]) -> Result<Vec<Value>, TranslationIssue> {
    let mut source: Value = serde_yaml::from_slice(body).map_err(|_error| INVALID)?;
    source.apply_merge().map_err(|_error| INVALID)?;
    let Some(Value::Sequence(items)) = source
        .as_mapping_mut()
        .and_then(|root| root.remove("proxies"))
    else {
        return Err(INVALID);
    };
    Ok(items)
}

fn flag(group: &mut Mapping, key: &str) -> Result<bool, TranslationIssue> {
    group
        .remove(key)
        .map_or(Ok(false), |v| v.as_bool().ok_or(INVALID))
}

fn expand_group(
    group: &mut Value,
    local: &[String],
    providers: &BTreeMap<String, Vec<String>>,
    declared: &BTreeSet<String>,
    budget: &mut usize,
) -> Result<(), TranslationIssue> {
    // Leave the host group intact for its separate owner/credential check.
    if name(group)? == "ZEPHYR-SPEED-TEST" && group.get("x-zephyr-owner").is_some() {
        return Ok(());
    }
    let fields = group.as_mapping_mut().ok_or(INVALID)?;
    if let Some(items) = fields.get("proxies") {
        for item in items.as_sequence().ok_or(INVALID)? {
            let tag = item.as_str().ok_or(INVALID)?;
            if !declared.contains(tag)
                && !matches!(
                    tag,
                    "DIRECT" | "GLOBAL" | "REJECT" | "REJECT-DROP" | "PASS" | "COMPATIBLE"
                )
            {
                return Err(INVALID);
            }
        }
    }
    let all = flag(fields, "include-all")?;
    let own = flag(fields, "include-all-proxies")? || all;
    let every = flag(fields, "include-all-providers")? || all;
    let references = fields.remove("use");
    if !own && !every && references.is_none() {
        return Ok(());
    }
    if ["filter", "exclude-filter", "exclude-type"]
        .iter()
        .any(|k| fields.contains_key(*k))
    {
        return Err(INVALID);
    }
    let members = fields
        .entry(Value::from("proxies"))
        .or_insert_with(|| Value::Sequence(Vec::new()))
        .as_sequence_mut()
        .ok_or(INVALID)?;
    let mut extend = |items: &[String]| -> Result<(), TranslationIssue> {
        *budget = budget.checked_sub(items.len()).ok_or(INVALID)?;
        members.extend(items.iter().cloned().map(Value::String));
        Ok(())
    };
    if own {
        extend(local)?;
    }
    if every {
        for items in providers.values() {
            extend(items)?;
        }
    } else if let Some(list) = references {
        for key in list.as_sequence().ok_or(INVALID)? {
            extend(providers.get(key.as_str().ok_or(INVALID)?).ok_or(INVALID)?)?;
        }
    }
    if members.is_empty() {
        return Err(INVALID);
    }
    Ok(())
}

pub(super) fn expand(
    source: &mut Value,
    supplied: Vec<(String, Vec<u8>)>,
) -> Result<Expansion, TranslationIssue> {
    let mut remaining = MAX_BYTES;
    let mut bodies = BTreeMap::new();
    for (key, body) in supplied {
        remaining = remaining.checked_sub(body.len()).ok_or(INVALID)?;
        if bodies.insert(key, body).is_some() {
            return Err(INVALID);
        }
    }
    let root = source.as_mapping_mut().ok_or(INVALID)?;
    let definitions = root
        .remove("proxy-providers")
        .unwrap_or_else(|| Value::Mapping(Mapping::new()));
    let definitions_map = definitions
        .as_mapping()
        .filter(|v| v.len() <= 256)
        .ok_or(INVALID)?;
    let mut expanded = BTreeMap::new();
    let mut batches = BTreeMap::new();
    let mut origins = BTreeMap::new();
    let mut proxies = match root.remove("proxies") {
        Some(Value::Sequence(items)) => items,
        None => Vec::new(),
        _ => return Err(INVALID),
    };
    let own = proxies.len();
    if own > MAX_NODES {
        return Err(INVALID);
    }
    let mut sorted = proxies
        .iter()
        .enumerate()
        .map(|(i, v)| name(v).map(|tag| (tag.to_owned(), i)))
        .collect::<Result<Vec<_>, _>>()?;
    sorted.sort_unstable();
    let (local, mut automatic): (Vec<_>, Vec<_>) = sorted.into_iter().unzip();
    for (provider, (key, definition)) in definitions_map.iter().enumerate() {
        let id = key.as_str().filter(|v| !v.is_empty()).ok_or(INVALID)?;
        if ["override", "filter", "exclude-filter", "exclude-type"]
            .iter()
            .any(|k| definition.get(*k).is_some())
        {
            return Err(INVALID);
        }
        let batch = match definition.get("type").and_then(Value::as_str) {
            Some("inline") => definition
                .get("payload")
                .and_then(Value::as_sequence)
                .ok_or(INVALID)?
                .clone(),
            Some("http" | "file") => nodes(&bodies.remove(id).ok_or(INVALID)?)?,
            _ => return Err(INVALID),
        };
        if batch.is_empty() || batch.len() > MAX_NODES.saturating_sub(proxies.len()) {
            return Err(INVALID);
        }
        batches.insert(id, proxies.len()..proxies.len() + batch.len());
        let mut names = Vec::with_capacity(batch.len());
        for (member, node) in batch.into_iter().enumerate() {
            if node
                .get("type")
                .and_then(Value::as_str)
                .is_none_or(|t| t.eq_ignore_ascii_case(crate::canonical::NATIVE_TYPE))
            {
                // A previous approval of the parent does not cover a refresh.
                return Err(INVALID);
            }
            origins.insert(proxies.len(), ProviderNode { provider, member });
            names.push(name(&node)?.to_owned());
            proxies.push(node);
        }
        expanded.insert(id.to_owned(), names);
    }
    if !bodies.is_empty() {
        return Err(INVALID);
    }
    if !proxies.is_empty() {
        root.insert(Value::from("proxies"), Value::Sequence(proxies));
    }
    let mut budget = MAX_EDGES;
    if let Some(groups) = root.get_mut("proxy-groups") {
        let list = groups.as_sequence_mut().ok_or(INVALID)?;
        let mut declared: BTreeSet<_> = local.iter().cloned().collect();
        for group in list.iter() {
            declared.insert(name(group)?.to_owned());
        }
        for group in list {
            expand_group(group, &local, &expanded, &declared, &mut budget)?;
        }
    }
    automatic.extend(batches.into_values().flatten());
    Ok(Expansion {
        own,
        origins,
        automatic,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::managed::{prepare, AuditedConfig, Host, NativeTrust, Providers};
    use serde_json::json;

    const SOURCE: &str = "mixed-port: 17890\nexternal-controller: 127.0.0.1:19090\nsecret: abcdefghijklmnopqrstuvwxyz012345\nproxies: [{name: E, type: http, server: 127.0.0.1, port: 44444}, {name: B, type: http, server: 127.0.0.1, port: 44445}]\nproxy-providers:\n  z: {type: inline, payload: [{name: P, type: http, server: 127.0.0.1, port: 55555}]}\n  a: {type: http, url: 'https://list.invalid/'}\nproxy-groups: [{name: G, type: select, use: [z,a]}]\nrules: ['MATCH,G']\n";
    const BODY: &str = "proxies: [{name: Q, type: http, server: 127.0.0.1, port: 4567}]";

    fn candidate(text: &str, supplied: &[(&str, &str)]) -> Result<AuditedConfig, &'static str> {
        let build = crate::singbox::render::tests::build("1.14.10").map_err(|_issue| "build")?;
        let providers = Providers {
            proxies: supplied
                .iter()
                .map(|(k, v)| ((*k).to_owned(), v.as_bytes().to_owned()))
                .collect(),
            ..Providers::default()
        };
        let host = Host {
            profile_id: "example",
            controller_port: 19090,
            secret: "abcdefghijklmnopqrstuvwxyz012345",
        };
        prepare(
            text,
            &build,
            providers,
            NativeTrust::ApprovedSnapshot,
            &host,
            None,
            [0; 32],
        )
        .map_err(|_issue| "translation")?
        .bind(BTreeMap::new())
        .map_err(|_issue| "binding")?
        .finish(&[])
        .map_err(|_issue| "audit")
    }

    #[test]
    fn explicit_provider_order_differs_from_automatic_order_and_global() -> Result<(), &'static str>
    {
        for (mode, expected) in [
            ("use: [z,a]", json!(["P", "Q"])),
            ("include-all: true", json!(["B", "E", "Q", "P"])),
            ("include-all-providers: true", json!(["Q", "P"])),
            (
                "include-all-proxies: true, use: [z,a]",
                json!(["B", "E", "P", "Q"]),
            ),
        ] {
            let config = candidate(&SOURCE.replace("use: [z,a]", mode), &[("a", BODY)])?;
            let output: serde_json::Value =
                serde_json::from_slice(config.bytes()).map_err(|_error| "output")?;
            assert_eq!(output.pointer("/outbounds/0/outbounds"), Some(&expected));
            assert_eq!(
                output.pointer("/outbounds/1/outbounds"),
                Some(&json!(["DIRECT", "REJECT", "E", "B", "G"]))
            );
            assert_eq!(
                config.paths().providers.get(&3),
                Some(&ProviderNode {
                    provider: 1,
                    member: 0
                })
            );
        }
        Ok(())
    }

    #[test]
    fn provider_nodes_cannot_supply_unresolved_static_references() {
        for source in [
            SOURCE.replace("use: [z,a]", "proxies: [Q]"),
            SOURCE.replace("MATCH,G", "MATCH,Q"),
            SOURCE.replace("use: [z,a]", "proxies: [Q], x-zephyr-owner: forged")
                .replace("name: G,", "name: ZEPHYR-SPEED-TEST,")
                .replace("MATCH,G", "MATCH,ZEPHYR-SPEED-TEST"),
            SOURCE.replace("'MATCH,G'", "'DOMAIN,example.invalid,Q','MATCH,G'"),
            SOURCE.replace("name: E,", "name: E, dialer-proxy: Q,"),
            format!("{SOURCE}listeners: [{{name: local, type: http, listen: 127.0.0.1, port: 19000, proxy: Q}}]\n"),
        ] {
            assert!(candidate(&source, &[("a", BODY)]).is_err());
        }
    }

    #[test]
    fn provider_must_be_present_unique_and_cannot_inherit_native_approval() {
        for inputs in [
            vec![],
            vec![("a", BODY), ("a", BODY)],
            vec![("a", BODY), ("extra", BODY)],
            vec![("a", "proxies: []")],
        ] {
            assert!(candidate(SOURCE, &inputs).is_err());
        }
        for body in [
            BODY.replace("name: Q", "name: E"),
            BODY.replace(
                "type: http",
                "type: x-native, kernel: sing-box, outbound: {type: ssh}",
            ),
        ] {
            assert!(candidate(SOURCE, &[("a", &body)]).is_err());
        }
        assert!(candidate(
            &SOURCE.replace("use: [z,a]", "use: [missing]"),
            &[("a", BODY)]
        )
        .is_err());
    }
}
