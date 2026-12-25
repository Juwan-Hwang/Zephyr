//! Temporary SOCKS nodes keep references alive through conversion. They must
//! be removed before any candidate is inspected, saved or checked by a child.
use super::outbound::{NativeOutbound, NativeTrust, OutboundIssue};
use serde_json::{json, Value as Json};
use serde_yaml::Value as Yaml;
use std::collections::{BTreeMap, BTreeSet};

const MARKER: &str = "zephyr-native-slot-";

/// Consume a merge-resolved working copy. The temporary representation only
/// crosses the in-memory converter boundary. A changed tag, unexpected shape
/// or missing replacement invalidates the entire result.
pub fn translate_with_native<E: From<OutboundIssue>>(
    mut working: Yaml,
    trust: NativeTrust,
    convert: impl FnOnce(&Yaml) -> Result<Json, E>,
) -> Result<Json, E> {
    let mut slots = BTreeMap::new();
    let mut reserved = BTreeSet::new();
    reserve_identifiers(&working, &mut reserved);
    let mut available = (0..usize::MAX).filter(|i| !reserved.contains(i));
    let mut allocated = BTreeSet::new();
    if let Some(nodes) = working.get_mut("proxies").and_then(Yaml::as_sequence_mut) {
        for node in nodes {
            if !node
                .get("type")
                .and_then(Yaml::as_str)
                .is_some_and(|kind| kind.eq_ignore_ascii_case(crate::canonical::NATIVE_TYPE))
            {
                continue;
            }
            let native = NativeOutbound::preserve(node, trust)?;
            let name = node
                .get("name")
                .and_then(Yaml::as_str)
                .ok_or(OutboundIssue::InvalidShape)?;
            let index = available.next().ok_or(OutboundIssue::Reference)?;
            allocated.insert(index);
            let server = format!("{MARKER}{index}.invalid");
            let stub =
                json!({"name":name, "type":"socks5", "server":server, "port":65534, "udp":true});
            let expected = json!({"tag":name, "type":"socks", "version":"5", "server":server, "server_port":65534});
            if slots.insert(name.to_owned(), (expected, native)).is_some() {
                return Err(OutboundIssue::Reference.into());
            }
            *node = serde_yaml::to_value(stub).map_err(|_error| OutboundIssue::InvalidShape)?;
        }
    }
    let mut output = convert(&working)?;
    let replaced = !slots.is_empty();
    if replaced {
        let outbounds = output
            .get_mut("outbounds")
            .and_then(Json::as_array_mut)
            .ok_or(OutboundIssue::Reference)?;
        for outbound in outbounds {
            let tag = tag_of(outbound)?;
            if let Some((expected, native)) = slots.remove(tag) {
                if *outbound != expected {
                    return Err(OutboundIssue::Reference.into());
                }
                *outbound = native.into_body();
            }
        }
        if !slots.is_empty() || contains_marker(&output, &allocated) {
            return Err(OutboundIssue::Reference.into());
        }
    }
    validate_selectors(&output).map_err(OutboundIssue::Selector)?;
    if replaced {
        validate_edges(&output)?;
    }
    Ok(output)
}

// The kernel's check command accepts defaults that fail at selector startup.
// Report only the outbound index, even if a tag contains credentials.
pub(super) fn validate_selectors(output: &Json) -> Result<(), usize> {
    let Some(items) = output.get("outbounds").and_then(Json::as_array) else {
        return Ok(());
    };
    if !items
        .iter()
        .any(|item| item.get("type").and_then(Json::as_str) == Some("selector"))
    {
        return Ok(());
    }
    let mut tags = BTreeSet::new();
    let mut duplicates = BTreeSet::new();
    let endpoints = output
        .get("endpoints")
        .and_then(Json::as_array)
        .into_iter()
        .flatten();
    for node in items.iter().chain(endpoints) {
        if let Some(tag) = node.get("tag").and_then(Json::as_str) {
            if !tags.insert(tag) {
                duplicates.insert(tag);
            }
        }
    }
    for (i, node) in items.iter().enumerate() {
        if node.get("type").and_then(Json::as_str) != Some("selector") {
            continue;
        }
        let members = node
            .get("outbounds")
            .and_then(Json::as_array)
            .filter(|v| !v.is_empty())
            .ok_or(i)?;
        let default = node
            .get("default")
            .map(|value| value.as_str().ok_or(i))
            .transpose()?
            .unwrap_or_default();
        let mut found = default.is_empty();
        for member in members {
            let tag = member.as_str().filter(|s| !s.is_empty()).ok_or(i)?;
            if !tags.contains(tag)
                || duplicates.contains(tag)
                || node.get("tag").and_then(Json::as_str) == Some(tag)
            {
                return Err(i);
            }
            found |= default == tag;
        }
        if !found {
            return Err(i);
        }
    }
    Ok(())
}

fn tag_of(node: &Json) -> Result<&str, OutboundIssue> {
    node.get("tag")
        .and_then(Json::as_str)
        .filter(|s| !s.is_empty())
        .ok_or(OutboundIssue::Reference)
}

// Scan once, including keys and embedded strings. Reserving every matching
// source ID avoids both false positives and repeated full-document searches.
fn identifiers(text: &str) -> impl Iterator<Item = usize> + '_ {
    text.match_indices(MARKER).filter_map(|(start, _)| {
        let rest = text.get(start + MARKER.len()..)?;
        let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
        if !rest.get(digits..)?.starts_with(".invalid") || (digits > 1 && rest.starts_with('0')) {
            return None;
        }
        rest.get(..digits)?.parse().ok()
    })
}

fn reserve_identifiers(value: &Yaml, reserved: &mut BTreeSet<usize>) {
    match value {
        Yaml::Mapping(fields) => {
            for (key, item) in fields {
                reserve_identifiers(key, reserved);
                reserve_identifiers(item, reserved);
            }
        }
        Yaml::Sequence(items) => {
            for item in items {
                reserve_identifiers(item, reserved);
            }
        }
        Yaml::Tagged(tagged) => reserve_identifiers(&tagged.value, reserved),
        Yaml::String(s) => reserved.extend(identifiers(s)),
        Yaml::Null | Yaml::Number(_) | Yaml::Bool(_) => {}
    }
}

fn contains_marker(value: &Json, allocated: &BTreeSet<usize>) -> bool {
    let leaked = |text: &str| identifiers(text).any(|id| allocated.contains(&id));
    match value {
        Json::Object(map) => map
            .iter()
            .any(|(key, item)| leaked(key) || contains_marker(item, allocated)),
        Json::Array(items) => items.iter().any(|item| contains_marker(item, allocated)),
        Json::String(s) => leaked(s),
        Json::Null | Json::Number(_) | Json::Bool(_) => false,
    }
}

// Include group membership in the cycle check. A detour into a selector
// containing the original node is recursive even when it is not selected yet.
pub(super) fn validate_edges(output: &Json) -> Result<(), OutboundIssue> {
    let mut graph = BTreeMap::new();
    for key in ["outbounds", "endpoints"] {
        let Some(items) = output.get(key) else {
            continue;
        };
        for node in items.as_array().ok_or(OutboundIssue::Reference)? {
            let mut edges = Vec::new();
            if let Some(detour) = node.get("detour") {
                edges.push(detour.as_str().ok_or(OutboundIssue::Reference)?);
            }
            if let Some(members) = node.get("outbounds") {
                for member in members.as_array().ok_or(OutboundIssue::Reference)? {
                    edges.push(member.as_str().ok_or(OutboundIssue::Reference)?);
                }
            }
            if graph.insert(tag_of(node)?, edges).is_some() {
                return Err(OutboundIssue::Reference);
            }
        }
    }
    let mut done = BTreeSet::new();
    let mut visiting = BTreeSet::new();
    for &root in graph.keys() {
        let mut stack = vec![(root, false)];
        while let Some((tag, leaving)) = stack.pop() {
            if leaving {
                visiting.remove(tag);
                done.insert(tag);
            } else if !done.contains(tag) {
                if !visiting.insert(tag) {
                    return Err(OutboundIssue::Reference);
                }
                let edges = graph.get(tag).ok_or(OutboundIssue::Reference)?;
                stack.push((tag, true));
                stack.extend(edges.iter().map(|&edge| (edge, false)));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn convert(output: Json) -> Result<Json, OutboundIssue> {
        let source = serde_yaml::from_str("proxies: [{name: X, type: x-native, kernel: sing-box, outbound: {type: ssh, server: example.invalid, detour: G}}]").map_err(|_error| OutboundIssue::InvalidShape)?;
        translate_with_native(source, NativeTrust::ApprovedSnapshot, |copy| {
            let first = copy
                .get("proxies")
                .and_then(|nodes| nodes.get(0))
                .ok_or(OutboundIssue::InvalidShape)?;
            assert_eq!(first.get("type").and_then(Yaml::as_str), Some("socks5"));
            assert!(first.get("outbound").is_none());
            Ok(output)
        })
    }

    #[test]
    fn only_exact_unique_slots_with_closed_chains_are_replaced() -> Result<(), OutboundIssue> {
        let stub = json!({"tag":"X", "type":"socks", "version":"5", "server":"zephyr-native-slot-0.invalid", "server_port":65534});
        let group = json!({"tag":"G", "type":"selector", "outbounds":["P"]});
        let exit = json!({"tag":"P", "type":"ssh"});
        let output = convert(json!({"outbounds":[stub, group, exit]}))?;
        assert_eq!(
            output.pointer("/outbounds/0"),
            Some(&json!({"tag":"X", "type":"ssh", "server":"example.invalid", "detour":"G"}))
        );
        for bad in [
            json!({"outbounds":[group, exit]}),
            json!({"outbounds":[stub, stub, group, exit]}),
            json!({"outbounds":[stub, group, exit], "endpoints":[{"tag":"X"}]}),
            json!({"outbounds":[stub, group, exit], "url":"http://zephyr-native-slot-0.invalid/"}),
            json!({"outbounds":[stub, group, exit], "nested":[{"zephyr-native-slot-0.invalid":true}]}),
            json!({"outbounds":[stub, group, exit], "extra":stub}),
            json!({"outbounds":[stub, {"tag":"G", "outbounds":["X"]}]}),
            json!({"outbounds":[{"tag":"X", "type":"direct"}, group, exit]}),
        ] {
            assert_eq!(convert(bad), Err(OutboundIssue::Reference));
        }
        assert_eq!(
            convert(json!({"outbounds":[stub, group]})),
            Err(OutboundIssue::Selector(1))
        );
        Ok(())
    }

    #[test]
    fn native_and_managed_selectors_require_a_resolvable_member() -> serde_json::Result<()> {
        use crate::{NativeConfig, NativeIssue};
        for default in [None, Some(""), Some("proxy"), Some("gone"), Some("extra")] {
            let mut selector = json!({"tag":"G","type":"selector","outbounds":["proxy"]});
            if let (Some(tag), Some(fields)) = (default, selector.as_object_mut()) {
                fields.insert("default".to_owned(), json!(tag));
            }
            let config = json!({"outbounds":[{"type":"direct","tag":"proxy"},selector,{"type":"direct","tag":"extra"}]});
            let bytes = serde_json::to_vec(&config)?;
            let invalid = matches!(default, Some("gone" | "extra"));
            assert_eq!(
                NativeConfig::inspect(&bytes).err(),
                invalid.then_some(NativeIssue::Selector(1))
            );
            let result: Result<Json, OutboundIssue> =
                translate_with_native(Yaml::Null, NativeTrust::Unconfirmed, |_| Ok(config));
            assert_eq!(result.err(), invalid.then_some(OutboundIssue::Selector(1)));
        }
        Ok(())
    }
}
