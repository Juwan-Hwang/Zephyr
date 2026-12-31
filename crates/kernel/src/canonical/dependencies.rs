//! Source-side dependency analysis. No policy is rewritten here: in particular
//! an invalid path never becomes an instruction to use DIRECT.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use serde::Serialize;
use serde_yaml::Value;
use zephyr_core::config::sanitizer::merged_mapping_get;

use crate::{Impact, ImpactCode, SourceRef};

mod routes;

/// Source order is retained even when removal changes the output indices.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NodeMapping {
    pub source: SourceRef,
    pub target_index: Option<usize>,
}

pub(super) const BUILTINS: &[&str] = &[
    "DIRECT",
    "REJECT",
    "REJECT-DROP",
    "PASS",
    "PASS-RULE",
    "COMPATIBLE",
];
const MAX_EDGES: usize = 250_000;

fn field<'a>(value: &'a Value, key: &str) -> Option<&'a Value> {
    merged_mapping_get(value.as_mapping()?, key, 0)
}

fn section(key: &str) -> SourceRef {
    SourceRef::Section {
        name: key.to_owned(),
    }
}

fn problem(source: SourceRef, code: ImpactCode, object: &str) -> Box<Impact> {
    Box::new(Impact {
        code,
        source,
        object: object.to_owned(),
        original_behavior: "required outbound reference".to_owned(),
        target_behavior: "no verified route".to_owned(),
        blocked: true,
        repair: Some("restore the referenced outbound or choose a compatible kernel".to_owned()),
    })
}

fn unknown(key: &str) -> Box<Impact> {
    problem(section(key), ImpactCode::PathUnknown, key)
}

fn list<'a>(value: &'a Value, key: &str) -> Result<&'a [Value], Box<Impact>> {
    match field(value, key) {
        None => Ok(&[]),
        Some(items) => items
            .as_sequence()
            .map(Vec::as_slice)
            .ok_or_else(|| unknown(key)),
    }
}

struct Entry<'a> {
    name: &'a str,
    source: SourceRef,
    dependencies: Vec<&'a str>,
    unsupported: bool,
}

impl<'a> Entry<'a> {
    fn read(
        value: &'a Value,
        index: usize,
        group: bool,
        unsupported: &[&str],
    ) -> Result<Self, Box<Impact>> {
        let key = if group { "proxy-groups" } else { "proxies" };
        let required = |field_name| {
            field(value, field_name)
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| unknown(key))
        };
        let name = required("name")?;
        let kind = required("type")?;
        let source = if group {
            SourceRef::Group {
                index,
                name: name.to_owned(),
            }
        } else {
            SourceRef::Proxy {
                index,
                name: name.to_owned(),
            }
        };
        if name == "GLOBAL" && !(group && kind == "select") {
            return Err(problem(source, ImpactCode::AmbiguousName, name));
        }
        let mut dependencies = Vec::new();
        if group {
            let members = list(value, "proxies")?;
            if members.len() > MAX_EDGES {
                return Err(unknown(key));
            }
            for member in members {
                dependencies.push(member.as_str().ok_or_else(|| unknown(key))?);
            }
        } else if let Some(dialer) = field(value, "dialer-proxy") {
            let target = dialer.as_str().ok_or_else(|| unknown(key))?;
            if !target.is_empty() {
                dependencies.push(target);
            }
        }
        Ok(Self {
            name,
            source,
            dependencies,
            unsupported: !group && unsupported.iter().any(|t| t.eq_ignore_ascii_case(kind)),
        })
    }
}

/// Resolve the static graph once, from leaves towards their dependents. The
/// queue avoids recursion on long dialer chains and repeated work on shared
/// exits. A cycle involving a group is just as unsafe as a pure dialer cycle.
fn resolve<'a>(entries: &[Entry<'a>]) -> Result<BTreeSet<&'a str>, Box<Impact>> {
    let mut remaining = BTreeMap::new();
    let mut parents = BTreeMap::<&str, Vec<&Entry<'a>>>::new();
    let mut ready = VecDeque::new();
    for entry in entries {
        if BUILTINS.contains(&entry.name) || remaining.insert(entry.name, 0_usize).is_some() {
            return Err(problem(
                entry.source.clone(),
                ImpactCode::AmbiguousName,
                entry.name,
            ));
        }
    }
    for entry in entries {
        let mut count = 0;
        for &child in &entry.dependencies {
            // An explicit GLOBAL selector is a real vertex, including for cycle detection.
            if BUILTINS.contains(&child) || (child == "GLOBAL" && !remaining.contains_key(child)) {
                continue;
            }
            if !remaining.contains_key(child) {
                return Err(problem(
                    entry.source.clone(),
                    ImpactCode::PathUnknown,
                    child,
                ));
            }
            parents.entry(child).or_default().push(entry);
            count += 1;
        }
        remaining.insert(entry.name, count);
        if count == 0 {
            ready.push_back(entry);
        }
    }
    let mut dropped = BTreeSet::new();
    while let Some(entry) = ready.pop_front() {
        if entry.unsupported
            || (matches!(entry.source, SourceRef::Proxy { .. })
                && entry
                    .dependencies
                    .iter()
                    .any(|target| dropped.contains(target)))
        {
            dropped.insert(entry.name);
        }
        for parent in parents.remove(entry.name).unwrap_or_default() {
            let count = remaining
                .get_mut(parent.name)
                .ok_or_else(|| unknown("dialer-proxy"))?;
            *count -= 1;
            if *count == 0 {
                ready.push_back(parent);
            }
        }
    }
    if let Some(entry) = entries.iter().find(|e| remaining.get(e.name) != Some(&0)) {
        return Err(problem(
            entry.source.clone(),
            ImpactCode::PathUnknown,
            entry.name,
        ));
    }
    Ok(dropped)
}

/// Compute the node mapping and non-blocking losses for a proposed strip.
/// `selections` includes both active and remembered (group, member) pairs.
/// This static pass alone does not authorize delivery. The renderer must
/// also check the final serialized output and pin any dynamic dependencies.
///
/// # Errors
/// Returns the first ambiguous or unsafe dependency, never a partial mapping.
pub fn analyze_dependencies(
    config: &Value,
    unsupported: &[&str],
    selections: &[(&str, &str)],
) -> Result<(Vec<NodeMapping>, Vec<Impact>), Box<Impact>> {
    let nodes = list(config, "proxies")?;
    let groups = list(config, "proxy-groups")?;
    let mut budget = MAX_EDGES;
    let mut entries = Vec::new();
    for (items, group) in [(nodes, false), (groups, true)] {
        for (index, value) in items.iter().enumerate() {
            let entry = Entry::read(value, index, group, unsupported)?;
            budget = budget
                .checked_sub(1 + entry.dependencies.len())
                .ok_or_else(|| unknown("proxies"))?;
            entries.push(entry);
        }
    }
    let dropped = resolve(&entries)?;
    let mut mapping = Vec::with_capacity(nodes.len());
    let mut impacts = Vec::new();
    for entry in entries.iter().take(nodes.len()) {
        let target_index = if dropped.contains(entry.name) {
            impacts.push(Impact {
                code: if entry.unsupported {
                    ImpactCode::UnsupportedNodeDropped
                } else {
                    ImpactCode::DialerLost
                },
                source: entry.source.clone(),
                object: entry.name.to_owned(),
                original_behavior: "configured outbound".to_owned(),
                target_behavior: "removed".to_owned(),
                blocked: false,
                repair: Some("choose a compatible kernel".to_owned()),
            });
            None
        } else {
            Some(mapping.len() - impacts.len())
        };
        mapping.push(NodeMapping {
            source: entry.source.clone(),
            target_index,
        });
    }
    if !dropped.is_empty() {
        check_groups(entries.iter().skip(nodes.len()), &dropped, selections)?;
        routes::check(config, &entries, &dropped, budget)?;
    }
    Ok((mapping, impacts))
}

fn check_groups<'a>(
    groups: impl Iterator<Item = &'a Entry<'a>>,
    dropped: &BTreeSet<&str>,
    selections: &[(&str, &str)],
) -> Result<(), Box<Impact>> {
    let mut lost_selections = BTreeSet::new();
    for &(group, member) in selections {
        if dropped.contains(member) {
            lost_selections.insert(group);
        }
    }
    for group in groups {
        let mut retained = group
            .dependencies
            .iter()
            .filter(|member| !dropped.contains(**member));
        let first = retained.next();
        let code = if first.is_none() && !group.dependencies.is_empty() {
            ImpactCode::GroupLosesExit
        } else if first != group.dependencies.first() {
            if first == Some(&"DIRECT") {
                ImpactCode::ImplicitDirect
            } else {
                ImpactCode::SelectionLost
            }
        } else if lost_selections.remove(group.name) {
            ImpactCode::SelectionLost
        } else {
            continue;
        };
        return Err(problem(group.source.clone(), code, group.name));
    }
    if !lost_selections.is_empty() {
        return Err(unknown("selection"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_chain_is_counted_once_in_source_order() -> Result<(), Box<dyn std::error::Error>> {
        let config: Value = serde_yaml::from_str("base: &b {type: naive, x-origin: other}\nproxies: [{name: c, type: ss, dialer-proxy: b}, {name: keep, type: ss}, {name: a, <<: *b}, {name: b, type: ss, dialer-proxy: a}, {name: d, type: ss, dialer-proxy: a}]")?;
        let original = config.clone();
        let (mapping, impacts) = analyze_dependencies(&config, &["naive"], &[])
            .map_err(|impact| format!("unexpected block: {:?}", impact.code))?;
        assert_eq!(
            mapping.iter().map(|m| m.target_index).collect::<Vec<_>>(),
            [None, Some(0), None, None, None]
        );
        assert_eq!(
            impacts
                .iter()
                .map(|i| i.object.as_str())
                .collect::<Vec<_>>(),
            ["c", "a", "b", "d"]
        );
        assert_eq!(config, original);
        Ok(())
    }

    #[test]
    fn missing_ambiguous_and_cyclic_references_block() -> serde_yaml::Result<()> {
        for text in [
            "proxies: [{name: a, type: ss, dialer-proxy: missing}]",
            "proxies: [{name: a, type: ss}, {name: a, type: naive}]",
            "proxies: [{name: a, type: ss, dialer-proxy: g}]\nproxy-groups: [{name: g, type: select, proxies: [a]}]",
            "proxies: [{name: a, type: ss, dialer-proxy: a}]",
        ] {
            let config = serde_yaml::from_str(text)?;
            assert!(analyze_dependencies(&config, &["naive"], &[]).is_err_and(|i| i.blocked));
        }
        Ok(())
    }

    #[test]
    fn group_default_and_selections_must_survive() -> serde_yaml::Result<()> {
        for (members, expected) in [
            ("a", Some(ImpactCode::GroupLosesExit)),
            ("a, DIRECT", Some(ImpactCode::ImplicitDirect)),
            ("a, keep", Some(ImpactCode::SelectionLost)),
            ("DIRECT, a", None),
            ("keep, a", None),
        ] {
            let config = serde_yaml::from_str(&format!("proxies: [{{name: a, type: naive}}, {{name: keep, type: ss}}]\nproxy-groups: [{{name: g, type: select, proxies: [{members}]}}]"))?;
            assert_eq!(
                analyze_dependencies(&config, &["naive"], &[])
                    .err()
                    .map(|i| i.code),
                expected
            );
            assert!(analyze_dependencies(&config, &["naive"], &[("g", "a")]).is_err());
        }
        Ok(())
    }
}
