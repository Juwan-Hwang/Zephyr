//! Expand a bounded provider snapshot before conversion. Keep the source
//! coordinates of each member so later comparisons never depend on its name.
pub mod plan;
use super::{paths::RepeatedMember, render::TranslationIssue};
use serde_yaml::{Mapping, Value};
use sha2::{Digest as _, Sha256};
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
    pub repeated: Vec<RepeatedMember>,
    pub unused: Vec<usize>,
    pub automatic: Vec<usize>,
    pub origins: BTreeMap<usize, ProviderNode>,
    pub sources: BTreeMap<usize, [u8; 32]>,
    pub inline: BTreeMap<usize, String>,
}

impl Expansion {
    // Called only after checking the entire source namespace. Two distinct
    // nodes with the same tag must never be conflated here.
    pub(super) fn normalize_members(&mut self, source: &mut Value) -> Result<(), TranslationIssue> {
        let Some(groups) = source.get_mut("proxy-groups") else {
            return Ok(());
        };
        for (group, node) in groups
            .as_sequence_mut()
            .ok_or(INVALID)?
            .iter_mut()
            .enumerate()
        {
            if host_group(node)? {
                continue;
            }
            let manual = node.get("type").and_then(Value::as_str) == Some("select");
            let Some(proxies) = node.get_mut("proxies") else {
                continue;
            };
            let members = proxies.as_sequence_mut().ok_or(INVALID)?;
            let mut seen = BTreeMap::new();
            let start = self.repeated.len();
            for (expanded, item) in members.iter().enumerate() {
                let tag = item.as_str().ok_or(INVALID)?;
                if let Some(&retained) = seen.get(tag) {
                    if !manual {
                        return Err(TranslationIssue::RepeatedAutomaticMember(group));
                    }
                    self.repeated.push(RepeatedMember {
                        group,
                        expanded,
                        retained,
                    });
                } else {
                    seen.insert(tag, seen.len());
                }
            }
            if start != self.repeated.len() {
                let mut duplicates = self
                    .repeated
                    .iter()
                    .skip(start)
                    .map(|v| v.expanded)
                    .peekable();
                let mut index = 0;
                members.retain(|_| {
                    let keep = duplicates.next_if_eq(&index).is_none();
                    index += 1;
                    keep
                });
            }
        }
        Ok(())
    }
}

// Work only on the merge-resolved copy. Nested values (including headers,
// native payloads and patches) and names are opaque to this decoder.
fn normalize(node: &mut Value) -> Result<(), TranslationIssue> {
    let fields = node.as_mapping_mut().ok_or(INVALID)?;
    for (mut key, value) in std::mem::take(fields) {
        let Value::String(name) = &mut key else {
            return Err(INVALID);
        };
        if !name.starts_with("x-") && !name.starts_with("X-") {
            // Go's EqualFold also matches e.g. U+017F to 's'. Refuse
            // unknown spellings instead of missing an effective constraint.
            if !name.is_ascii() {
                return Err(INVALID);
            }
            name.make_ascii_lowercase();
        }
        if fields.insert(key, value).is_some() {
            return Err(INVALID);
        }
    }
    Ok(())
}

fn normalize_proxy(node: &mut Value) -> Result<(), TranslationIssue> {
    normalize(node)?;
    if node
        .get("type")
        .and_then(Value::as_str)
        .is_some_and(|kind| kind.eq_ignore_ascii_case("vmess"))
    {
        let fields = node.as_mapping_mut().ok_or(INVALID)?;
        if let Some(value) = fields.remove("alterid") {
            if fields.contains_key("alter-id") {
                return Err(INVALID);
            }
            fields.insert(Value::from("alterId"), value);
        }
    }
    Ok(())
}

pub(super) fn normalize_fields(source: &mut Value) -> Result<(), TranslationIssue> {
    for section in ["proxy-providers", "rule-providers"] {
        if let Some(map) = source.get_mut(section) {
            for node in map.as_mapping_mut().ok_or(INVALID)?.values_mut() {
                normalize(node)?;
            }
        }
    }
    if let Some(groups) = source.get_mut("proxy-groups") {
        for (index, group) in groups
            .as_sequence_mut()
            .ok_or(INVALID)?
            .iter_mut()
            .enumerate()
        {
            normalize(group)?;
            // UDP eligibility can skip the matching rule and continue to a
            // later rejection. A selector with the same members cannot prove
            // that behavior, nor can a blanket reject emulate fallthrough.
            if group
                .get("disable-udp")
                .is_some_and(|v| v.as_bool() != Some(false))
            {
                return Err(TranslationIssue::GroupUdpPolicy(index));
            }
        }
    }
    Ok(())
}

fn supported_members(node: &Value) -> Result<(), TranslationIssue> {
    if ["override", "filter", "exclude-filter", "exclude-type"]
        .iter()
        .any(|key| node.get(*key).is_some())
    {
        return Err(INVALID);
    }
    Ok(())
}

fn host_group(group: &Value) -> Result<bool, TranslationIssue> {
    Ok(name(group)? == "ZEPHYR-SPEED-TEST" && group.get("x-zephyr-owner").is_some())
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

struct Names {
    entries: Vec<String>,
    bytes: usize,
}

impl Names {
    fn new(entries: Vec<String>) -> Result<Self, TranslationIssue> {
        let bytes = entries
            .iter()
            .try_fold(0usize, |sum, name| sum.checked_add(name.len()))
            .ok_or(INVALID)?;
        Ok(Self { entries, bytes })
    }
}

struct Budget {
    edges: usize,
    bytes: usize,
}

impl Budget {
    fn extend(
        &mut self,
        index: usize,
        members: &mut Vec<Value>,
        batch: &Names,
    ) -> Result<(), TranslationIssue> {
        let issue = TranslationIssue::GroupExpansionLimit(index);
        let edges = self.edges.checked_sub(batch.entries.len()).ok_or(issue)?;
        let bytes = self.bytes.checked_sub(batch.bytes).ok_or(issue)?;
        *self = Self { edges, bytes };
        members.extend(batch.entries.iter().cloned().map(Value::String));
        Ok(())
    }
}

fn expand_group(
    index: usize,
    group: &mut Value,
    local: &Names,
    providers: &BTreeMap<String, Names>,
    declared: &BTreeSet<String>,
    budget: &mut Budget,
) -> Result<(), TranslationIssue> {
    // Leave the host group intact for its separate owner/credential check.
    if host_group(group)? {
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
    let members = fields
        .entry(Value::from("proxies"))
        .or_insert_with(|| Value::Sequence(Vec::new()))
        .as_sequence_mut()
        .ok_or(INVALID)?;
    let mut extend = |items: &Names| budget.extend(index, members, items);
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

// Use the same coordinates during request planning and expansion. Implicit
// GLOBAL and include-all-proxies contain only locally declared nodes.
fn consumers(source: &Value) -> Result<BTreeSet<usize>, TranslationIssue> {
    let mut definitions = BTreeMap::new();
    if let Some(value) = source.get("proxy-providers") {
        let mapping = value
            .as_mapping()
            .filter(|m| m.len() <= 256)
            .ok_or(INVALID)?;
        for (index, key) in mapping.keys().enumerate() {
            definitions.insert(
                key.as_str().filter(|v| !v.is_empty()).ok_or(INVALID)?,
                index,
            );
        }
    }
    let mut used = BTreeSet::new();
    if let Some(groups) = source.get("proxy-groups") {
        for node in groups.as_sequence().ok_or(INVALID)? {
            if !host_group(node)? {
                supported_members(node)?;
            }
            let enabled = |key: &str| {
                node.get(key)
                    .map_or(Ok(false), |v| v.as_bool().ok_or(INVALID))
            };
            if enabled("include-all")? || enabled("include-all-providers")? {
                used.extend(definitions.values().copied());
            } else if let Some(list) = node.get("use") {
                for tag in list.as_sequence().ok_or(INVALID)? {
                    used.insert(
                        *definitions
                            .get(tag.as_str().ok_or(INVALID)?)
                            .ok_or(INVALID)?,
                    );
                }
            }
        }
    }
    if let Some(providers) = source.get("proxy-providers") {
        for (index, provider) in providers.as_mapping().ok_or(INVALID)?.values().enumerate() {
            if used.contains(&index) {
                supported_members(provider)?;
            }
        }
    }
    Ok(used)
}

pub(super) fn expand(
    source: &mut Value,
    supplied: Vec<(String, Vec<u8>)>,
) -> Result<Expansion, TranslationIssue> {
    let used = consumers(source)?;
    let mut unused = Vec::new();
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
    let mut sources = BTreeMap::new();
    let mut inline = BTreeMap::new();
    let mut proxies = match root.remove("proxies") {
        Some(Value::Sequence(items)) => items,
        None => Vec::new(),
        _ => return Err(INVALID),
    };
    let own = proxies.len();
    if own > MAX_NODES {
        return Err(INVALID);
    }
    for node in &mut proxies {
        normalize_proxy(node)?;
    }
    let mut sorted = proxies
        .iter()
        .enumerate()
        .map(|(i, v)| name(v).map(|tag| (tag.to_owned(), i)))
        .collect::<Result<Vec<_>, _>>()?;
    sorted.sort_unstable();
    let (local_tags, mut automatic): (Vec<_>, Vec<_>) = sorted.into_iter().unzip();
    for (provider, (key, definition)) in definitions_map.iter().enumerate() {
        if !used.contains(&provider) {
            unused.push(provider);
            continue;
        }
        let id = key.as_str().filter(|v| !v.is_empty()).ok_or(INVALID)?;
        let origin = serde_json::to_vec(&(
            id,
            definition.get("type"),
            definition.get("url"),
            definition.get("path"),
            definition.get("proxy"),
        ))
        .map_err(|_error| INVALID)?;
        sources.insert(provider, Sha256::digest(origin).into());
        let batch = match definition.get("type").and_then(Value::as_str) {
            Some("inline") => {
                inline.insert(provider, id.to_owned());
                definition
                    .get("payload")
                    .and_then(Value::as_sequence)
                    .ok_or(INVALID)?
                    .clone()
            }
            Some("http" | "file") => nodes(&bodies.remove(id).ok_or(INVALID)?)?,
            _ => return Err(INVALID),
        };
        if batch.is_empty() || batch.len() > MAX_NODES.saturating_sub(proxies.len()) {
            return Err(INVALID);
        }
        batches.insert(id, proxies.len()..proxies.len() + batch.len());
        let mut names = Vec::with_capacity(batch.len());
        for (member, mut node) in batch.into_iter().enumerate() {
            normalize_proxy(&mut node)?;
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
        expanded.insert(id.to_owned(), Names::new(names)?);
    }
    if !bodies.is_empty() {
        return Err(INVALID);
    }
    if !proxies.is_empty() {
        root.insert(Value::from("proxies"), Value::Sequence(proxies));
    }
    let local = Names::new(local_tags)?;
    let mut budget = Budget {
        edges: MAX_EDGES,
        bytes: MAX_BYTES,
    };
    if let Some(groups) = root.get_mut("proxy-groups") {
        let list = groups.as_sequence_mut().ok_or(INVALID)?;
        let mut declared: BTreeSet<_> = local.entries.iter().cloned().collect();
        for group in list.iter() {
            declared.insert(name(group)?.to_owned());
        }
        for (index, group) in list.iter_mut().enumerate() {
            expand_group(index, group, &local, &expanded, &declared, &mut budget)?;
        }
    }
    automatic.extend(batches.into_values().flatten());
    Ok(Expansion {
        own,
        repeated: Vec::new(),
        unused,
        origins,
        sources,
        inline,
        automatic,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::managed::{prepare, AuditedConfig, Host, NativeTrust, Providers};
    use serde_json::json;

    const SOURCE: &str = "mixed-port: 17890\nexternal-controller: 127.0.0.1:19090\nsecret: abcdefghijklmnopqrstuvwxyz012345\nproxies: [{name: E, type: http, server: 127.0.0.1, port: 44444}, {name: B, type: http, server: 127.0.0.1, port: 44445}]\nproxy-providers:\n  z: {type: inline, payload: [{name: P, type: http, server: 127.0.0.1, port: 55555}]}\n  a: {type: http, url: 'https://list.invalid/'}\nproxy-groups: [{name: G, type: select, use: [z,a]}]\nrules: ['NETWORK,UDP,REJECT', 'MATCH,G']\n";
    const BODY: &str = "proxies: [{name: Q, type: http, server: 127.0.0.1, port: 4567}]";

    fn candidate(text: &str, supplied: &[(&str, &str)]) -> Result<AuditedConfig, &'static str> {
        pending(text, supplied)?
            .finish(&[])
            .map_err(|_issue| "audit")
    }

    fn pending(
        text: &str,
        supplied: &[(&str, &str)],
    ) -> Result<crate::managed::BoundRules, &'static str> {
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
        .map_err(|_issue| "binding")
    }

    #[test]
    fn bundled_choices_distinguish_inline_from_independent_provider_fetches(
    ) -> Result<(), &'static str> {
        use crate::{control::Mode, managed::BundledSelections, mihomo::Choices};
        use std::sync::Arc;
        let body = r#"{"proxies":{
            "GLOBAL":{"name":"GLOBAL","type":"Selector","provider-name":"","dialer-proxy":"","all":["G"],"now":"G"},
            "G":{"name":"G","type":"Selector","provider-name":"","dialer-proxy":"","all":["P","Q"],"now":"P"}}}"#;
        let providers = r#"{"providers":{
            "z":{"name":"z","vehicleType":"Inline","proxies":[{"name":"P","type":"Http","provider-name":"z","dialer-proxy":""}]},
            "a":{"name":"a","vehicleType":"HTTP","proxies":[{"name":"Q","type":"Http","provider-name":"a","dialer-proxy":""}]}}}"#;
        for (name, allowed) in [("P", true), ("Q", false)] {
            let groups = body.replace(r#""now":"P""#, &format!(r#""now":"{name}""#));
            let choices =
                Choices::read(SOURCE, groups.as_bytes(), providers.as_bytes()).ok_or("readback")?;
            let live = BundledSelections::bind("example", SOURCE, Mode::Rule, Arc::new(choices))
                .ok_or("bind")?;
            assert_eq!(
                pending(SOURCE, &[("a", BODY)])?
                    .finish_bundled(&live)
                    .is_ok(),
                allowed
            );
        }
        Ok(())
    }

    #[test]
    fn disabled_group_udp_blocks_before_fetch_or_delivery() -> Result<(), &'static str> {
        let text = SOURCE
            .replace(
                "{name: G,",
                "{name: H, type: select, proxies: [E]}, {name: G,",
            )
            .replace("'MATCH,G'", "'DST-PORT,4567,G', 'MATCH,REJECT'");
        let with = |field: &str| text.replace("name: G,", &format!("name: G, {field},"));
        for field in [
            "disable-udp: true",
            "Disable-UDP: true",
            "<<: {disable-udp: true}",
            "disable-udp: 'false'",
        ] {
            let source = with(field);
            assert_eq!(
                super::plan::ProviderPlan::collect(&source, "p", [0; 32]).err(),
                Some(TranslationIssue::GroupUdpPolicy(1))
            );
            assert_eq!(pending(&source, &[("a", BODY)]).err(), Some("translation"));
        }
        candidate(&with("disable-udp: false"), &[("a", BODY)])?;
        Ok(())
    }

    #[test]
    fn folded_fields_cannot_bypass_download_or_selection_policy() -> Result<(), TranslationIssue> {
        for source in [
            SOURCE.replace("type: http, url:", "type: http, ſize-limit: 12, url:"),
            SOURCE.replace("use: [z,a]", "proxieſ: [E], use: [z,a]"),
        ] {
            assert_eq!(
                super::plan::ProviderPlan::collect(&source, "p", [0; 32]).err(),
                Some(INVALID)
            );
        }
        let text = SOURCE.replace("name: G", "name: 组, x-注释: 明文");
        let source = crate::singbox::render::document(&text)?;
        assert_eq!(
            source
                .get("proxy-groups")
                .and_then(|g| g.get(0))
                .and_then(|group| group.get("x-注释"))
                .and_then(Value::as_str),
            Some("明文")
        );
        Ok(())
    }

    #[test]
    fn mixed_case_dialers_are_audited_for_every_node_source() -> Result<(), &'static str> {
        for tag in ["E", "P", "Q"] {
            let with_field = |field: &str| {
                let name = format!("name: {tag},");
                let replacement = format!("{name} {field},");
                candidate(
                    &SOURCE.replace(&name, &replacement),
                    &[("a", &BODY.replace(&name, &replacement))],
                )
            };
            let config = with_field("<<: {Dialer-Proxy: B}")?;
            let output: serde_json::Value =
                serde_json::from_slice(config.bytes()).map_err(|_e| "json")?;
            let node = output
                .get("outbounds")
                .and_then(serde_json::Value::as_array)
                .and_then(|items| {
                    items.iter().find(|node| {
                        node.get("tag").and_then(serde_json::Value::as_str) == Some(tag)
                    })
                })
                .ok_or("missing node")?;
            assert_eq!(node.get("detour"), Some(&json!("B")));
            for invalid in [
                "Dialer-Proxy: absent",
                "Dialer-Proxy: B, dialer-proxy: DIRECT",
                "<<: {Dialer-Proxy: B}, DIALER-PROXY: B",
                "ſerver: other",
            ] {
                assert!(with_field(invalid).is_err());
            }
        }
        Ok(())
    }

    #[test]
    fn group_budget_counts_every_local_and_repeated_provider_name_before_copy(
    ) -> Result<(), TranslationIssue> {
        let local = Names::new(vec!["甲".to_owned()])?;
        let remote = Names::new(vec!["bb".to_owned()])?;
        let providers = BTreeMap::from([("p".to_owned(), remote)]);
        let group = || {
            serde_yaml::from_str::<Value>(
                "name: G\ntype: select\ninclude-all-proxies: true\nuse: [p,p]",
            )
            .map_err(|_e| INVALID)
        };
        for (edges, bytes, ok) in [(3, 7, true), (3, 6, false), (2, 7, false)] {
            let mut budget = Budget { edges, bytes };
            let mut source = group()?;
            let result = expand_group(
                9,
                &mut source,
                &local,
                &providers,
                &BTreeSet::new(),
                &mut budget,
            );
            assert_eq!(
                result.err(),
                (!ok).then_some(TranslationIssue::GroupExpansionLimit(9))
            );
            assert_eq!(
                source
                    .get("proxies")
                    .and_then(Value::as_sequence)
                    .map(Vec::len),
                Some(if ok { 3 } else { 2 })
            );
            assert_eq!(budget.bytes, if ok { 0 } else { bytes - 5 });
        }
        Ok(())
    }

    #[test]
    fn restore_requires_same_origin_and_endpoint_even_with_identical_source(
    ) -> Result<(), &'static str> {
        use crate::managed::{AuditIssue, Selection, SelectionOrigin};
        use crate::{singbox::paths::PathIssue, ImpactCode};
        let source = SOURCE.replace("use: [z,a]", "proxies: [B], use: [z,a]");
        let first = "proxies: [{name: Q, type: http, server: 127.0.0.1, port: 4567}, {name: N, type: http, server: 127.0.0.1, port: 4568}]";
        let reversed = "proxies: [{name: N, type: http, server: 127.0.0.1, port: 4568}, {name: Q, type: http, server: 127.0.0.1, port: 4567}]";
        let old = candidate(&source, &[("a", first)])?;
        for origin in [SelectionOrigin::Remembered, SelectionOrigin::Manual] {
            let proof = old
                .record_selections(&[Selection {
                    group: "G",
                    member: "Q",
                    origin,
                }])
                .map_err(|_e| "proof")?;
            for contents in [first, reversed, BODY] {
                let current = pending(&source, &[("a", contents)])?
                    .finish(&proof)
                    .map_err(|_e| "reorder")?;
                assert_eq!(current.paths().restore, vec![0]);
            }
            for (text, contents) in [
                (source.clone(), BODY.replace("4567", "4577")),
                (source.clone(), BODY.replace("type: http", "type: socks5")),
                (
                    source.clone(),
                    "proxies: [{name: Q, type: direct}]".to_owned(),
                ),
                (
                    source.replace("list.invalid", "different.invalid"),
                    BODY.to_owned(),
                ),
            ] {
                assert_eq!(
                    pending(&text, &[("a", &contents)])?.finish(&proof).err(),
                    Some(AuditIssue::Path(PathIssue::Selection(
                        0,
                        ImpactCode::SelectionLost
                    )))
                );
            }
        }
        Ok(())
    }

    #[test]
    fn explicit_provider_order_differs_from_automatic_order_and_global() -> Result<(), &'static str>
    {
        for (mode, expected) in [
            ("use: [z,a]", json!(["P", "Q"])),
            ("Use: [z,a]", json!(["P", "Q"])),
            ("Include-All: true", json!(["B", "E", "Q", "P"])),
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
    fn selectors_keep_first_occurrence_and_record_expanded_positions() -> Result<(), &'static str> {
        for (spec, expected, repeated) in [
            (
                "proxies: [E], include-all: true",
                json!(["E", "B", "Q", "P"]),
                vec![(2, 0)],
            ),
            (
                "use: [z,z,a,z,a]",
                json!(["P", "Q"]),
                vec![(1, 0), (3, 0), (4, 1)],
            ),
            (
                "proxies: [E,E,B,B], default-selected: B",
                json!(["E", "B"]),
                vec![(1, 0), (3, 1)],
            ),
        ] {
            let source = SOURCE.replace("use: [z,a]", spec);
            let supplied = [("a", BODY)];
            let config = candidate(
                &source,
                if spec.contains("default-selected") {
                    &[]
                } else {
                    &supplied
                },
            )?;
            let output: serde_json::Value =
                serde_json::from_slice(config.bytes()).map_err(|_e| "output")?;
            assert_eq!(output.pointer("/outbounds/0/outbounds"), Some(&expected));
            if spec.contains("default-selected") {
                assert_eq!(output.pointer("/outbounds/0/default"), Some(&json!("B")));
            }
            assert_eq!(
                config.paths().repeated,
                repeated
                    .into_iter()
                    .map(|(expanded, retained)| RepeatedMember {
                        group: 0,
                        expanded,
                        retained
                    })
                    .collect::<Vec<_>>()
            );
        }
        Ok(())
    }

    #[test]
    fn ambiguous_or_weighted_repetitions_block_before_conversion() -> Result<(), TranslationIssue> {
        let build = crate::singbox::render::tests::build("1.14.10")?;
        for (spec, body, issue) in [
            (
                "type: load-balance, use: [z,a,z]",
                BODY.to_owned(),
                TranslationIssue::RepeatedAutomaticMember(0),
            ),
            (
                "type: select, use: [z,a]",
                BODY.replace("name: Q", "name: P"),
                TranslationIssue::AmbiguousMember(0),
            ),
        ] {
            let providers = Providers {
                proxies: vec![("a".to_owned(), body.into_bytes())],
                ..Providers::default()
            };
            let source = SOURCE.replace("type: select, use: [z,a]", spec);
            assert_eq!(
                crate::singbox::render::translate(
                    &source,
                    &build,
                    providers,
                    NativeTrust::Unconfirmed
                )
                .err(),
                Some(issue)
            );
        }
        Ok(())
    }

    #[test]
    fn provider_nodes_cannot_supply_unresolved_static_references() {
        for source in [
            SOURCE.replace("use: [z,a]", "proxies: [Q], use: [a]"),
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
