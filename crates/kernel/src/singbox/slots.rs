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
    if let Some(nodes) = working.get_mut("proxies").and_then(Yaml::as_sequence_mut) {
        for (index, node) in nodes.iter_mut().enumerate() {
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
    if !slots.is_empty() {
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
        if !slots.is_empty() || contains_marker(&output) {
            return Err(OutboundIssue::Reference.into());
        }
        validate_edges(&output)?;
    }
    Ok(output)
}

fn tag_of(node: &Json) -> Result<&str, OutboundIssue> {
    node.get("tag")
        .and_then(Json::as_str)
        .filter(|s| !s.is_empty())
        .ok_or(OutboundIssue::Reference)
}

fn contains_marker(value: &Json) -> bool {
    match value {
        Json::Object(map) => map
            .iter()
            .any(|(key, item)| key.contains(MARKER) || contains_marker(item)),
        Json::Array(items) => items.iter().any(contains_marker),
        Json::String(s) => s.contains(MARKER),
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
            json!({"outbounds":[stub, group]}),
            json!({"outbounds":[stub, group, exit], "endpoints":[{"tag":"X"}]}),
            json!({"outbounds":[stub, group, exit], "extra":stub}),
            json!({"outbounds":[stub, {"tag":"G", "outbounds":["X"]}]}),
            json!({"outbounds":[{"tag":"X", "type":"direct"}, group, exit]}),
        ] {
            assert_eq!(convert(bad), Err(OutboundIssue::Reference));
        }
        Ok(())
    }
}
